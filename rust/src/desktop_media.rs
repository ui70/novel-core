// The desktop player receives clear bytes over a per-player loopback capability.
// Keys and original URLs stay inside the process; no decrypted movie is written.
use crate::cenc::{CencStream, MediaSource};
use crate::desktop_fetch::{
    fetch_known_range, fetch_range, shared_client, with_retries, FetchError, OpenError,
    CHUNK_TIMEOUT, PROBE_TIMEOUT,
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    ffi::{c_char, CStr, CString},
    fs::File,
    io::{ErrorKind, Read, Seek, SeekFrom},
    net::TcpListener,
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::Duration,
};
use tokio::{io::AsyncWriteExt, sync::Semaphore, time::timeout};
use tokio_util::sync::CancellationToken;

struct Source {
    file: Option<File>,
    url: String,
    size: u64,
    cache_start: u64,
    cache: Vec<u8>,
    /// Set when the session closes, so a stalled read stops retrying.
    cancelled: Arc<AtomicBool>,
    /// The last network failure, kept for classifying a failed decrypt open.
    last_error: Arc<Mutex<Option<FetchError>>>,
}
impl Source {
    fn open(url: String) -> Result<Self, OpenError> {
        let file = if url.starts_with("file:") {
            let path = url::Url::parse(&url)
                .map_err(|_| OpenError::new("离线文件地址无效", "file"))?
                .to_file_path()
                .map_err(|_| OpenError::new("离线文件地址无效", "file"))?;
            Some(File::open(path).map_err(|_| OpenError::new("离线文件不存在或无法读取", "file"))?)
        } else if !url.starts_with("https://") && !url.starts_with("http://") {
            Some(File::open(&url).map_err(|_| OpenError::new("离线文件不存在或无法读取", "file"))?)
        } else {
            None
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let size = if let Some(file) = &file {
            file.metadata()
                .map_err(|_| OpenError::new("无法读取文件长度", "file"))?
                .len()
        } else {
            let client = shared_client().ok_or(OpenError::new("无法初始化媒体连接", "other"))?;
            let (_, total) = with_retries(&cancelled, || {
                fetch_range(&client, &url, 0, 0, PROBE_TIMEOUT)
            })
            .map_err(OpenError::fetch)?;
            total
        };
        if size == 0 || size > i64::MAX as u64 {
            return Err(OpenError::new("媒体文件长度无效", "range"));
        }
        Ok(Self {
            file,
            url,
            size,
            cache_start: 0,
            cache: Vec::new(),
            cancelled,
            last_error: Arc::default(),
        })
    }
    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> Result<usize, ()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(());
        }
        if offset >= self.size {
            return Ok(0);
        }
        if let Some(file) = &mut self.file {
            file.seek(SeekFrom::Start(offset)).map_err(|_| ())?;
            return file.read(bytes).map_err(|_| ());
        }
        let cache_end = self
            .cache_start
            .checked_add(self.cache.len() as u64)
            .ok_or(())?;
        if offset < self.cache_start || offset >= cache_end {
            let end = offset
                .checked_add(1024 * 1024 - 1)
                .ok_or(())?
                .min(self.size - 1);
            let result = with_retries(&self.cancelled, || {
                let client = shared_client().ok_or(FetchError::Connect)?;
                fetch_known_range(&client, &self.url, offset, end, CHUNK_TIMEOUT, self.size)
            });
            let data = match result {
                Ok(data) => data,
                Err(error) => {
                    if let Ok(mut last) = self.last_error.lock() {
                        *last = Some(error);
                    }
                    return Err(());
                }
            };
            self.cache_start = offset;
            self.cache = data;
        }
        let start =
            usize::try_from(offset.checked_sub(self.cache_start).ok_or(())?).map_err(|_| ())?;
        let count = bytes
            .len()
            .min(self.cache.len().checked_sub(start).ok_or(())?);
        bytes[..count].copy_from_slice(&self.cache[start..start + count]);
        Ok(count)
    }
}
impl MediaSource for Source {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, ()> {
        Source::read_at(self, offset, buf)
    }
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

enum Reader {
    Clear(Box<Source>),
    Encrypted(Box<CencStream<Source>>),
}
impl Reader {
    fn size(&self) -> u64 {
        match self {
            Self::Clear(source) => source.size,
            Self::Encrypted(stream) => stream.size(),
        }
    }
    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> Result<usize, ()> {
        match self {
            Self::Clear(source) => source.read_at(offset, bytes),
            Self::Encrypted(stream) => stream.read_at(offset, bytes),
        }
    }
}
struct Session {
    reader: Mutex<Reader>,
    stop: CancellationToken,
    /// Both readers check this after taking the lock, before starting a read.
    /// The network reader also checks it before each retry.
    cancelled: Arc<AtomicBool>,
    size: u64,
    authority: String,
    path: String,
    sockets: Arc<Semaphore>,
    #[cfg(test)]
    writer_waiting: AtomicBool,
}

const PLAYER_SOCKET_LIMIT: usize = 8;
static GLOBAL_SOCKETS: Semaphore = Semaphore::const_new(32);

impl Session {
    fn close(&self) {
        self.sockets.close();
        self.cancelled.store(true, Ordering::Release);
        self.stop.cancel();
    }

    // Winsock can leave a blocking send pending after shutdown on a cloned
    // socket. Keep writes on the listener's runtime so close can cancel them.
    async fn write_all(
        &self,
        socket: &mut tokio::net::TcpStream,
        mut bytes: &[u8],
    ) -> std::io::Result<()> {
        while !bytes.is_empty() {
            if self.stop.is_cancelled() {
                return Err(ErrorKind::Interrupted.into());
            }
            let n = match socket.try_write(bytes) {
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    #[cfg(test)]
                    self.writer_waiting.store(true, Ordering::Release);
                    // Each successful partial write restarts the stall timeout.
                    let result = timeout(Duration::from_secs(3), socket.write(bytes)).await;
                    #[cfg(test)]
                    self.writer_waiting.store(false, Ordering::Release);
                    result??
                }
                result => result?,
            };
            if n == 0 {
                return Err(ErrorKind::WriteZero.into());
            }
            bytes = &bytes[n..];
        }
        Ok(())
    }
}
static SESSIONS: OnceLock<Mutex<HashMap<String, Arc<Session>>>> = OnceLock::new();
fn sessions() -> &'static Mutex<HashMap<String, Arc<Session>>> {
    SESSIONS.get_or_init(Default::default)
}

fn parse_range(header: Option<&str>, size: u64) -> Result<(u64, u64, bool), ()> {
    let Some(value) = header else {
        return Ok((0, size - 1, false));
    };
    let (start, end) = value
        .strip_prefix("bytes=")
        .ok_or(())?
        .split_once('-')
        .ok_or(())?;
    if end.contains(',') {
        return Err(());
    }
    let (start, end) = if start.is_empty() {
        let suffix: u64 = end.parse().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        (size.saturating_sub(suffix), size - 1)
    } else {
        (
            start.parse::<u64>().map_err(|_| ())?,
            if end.is_empty() {
                size - 1
            } else {
                end.parse::<u64>().map_err(|_| ())?.min(size - 1)
            },
        )
    };
    if start > end || start >= size {
        return Err(());
    }
    Ok((start, end, true))
}
async fn read_header(socket: impl tokio::io::AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    let mut reader = BufReader::new(socket.take(16 * 1024));
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        if reader.read_until(b'\n', &mut request).await? == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
    }
    Ok(request)
}

async fn serve(mut socket: tokio::net::TcpStream, session: &Arc<Session>) -> std::io::Result<()> {
    let request = timeout(Duration::from_secs(3), read_header(&mut socket)).await??;
    let request = String::from_utf8_lossy(&request);
    let mut lines = request.split("\r\n");
    let first: Vec<_> = lines.next().unwrap_or("").split_whitespace().collect();
    let mut host = None;
    let mut range = None;
    let mut origin = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            match name.to_ascii_lowercase().as_str() {
                "host" => host = Some(value.trim()),
                "range" => range = Some(value.trim()),
                "origin" => origin = true,
                _ => (),
            }
        }
    }
    if first.len() != 3
        || !matches!(first[0], "GET" | "HEAD")
        || first[1] != session.path
        || host != Some(session.authority.as_str())
        || origin
        || session.stop.is_cancelled()
    {
        return session
            .write_all(
                &mut socket,
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
    }
    let (mut position, end, partial) = match parse_range(range, session.size) {
        Ok(range) => range,
        Err(_) => {
            let header = format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", session.size);
            return session.write_all(&mut socket, header.as_bytes()).await;
        }
    };
    let status = if partial {
        "206 Partial Content"
    } else {
        "200 OK"
    };
    let mut header = format!("HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n", end - position + 1);
    if partial {
        header.push_str(&format!(
            "Content-Range: bytes {position}-{end}/{}\r\n",
            session.size
        ));
    }
    header.push_str("\r\n");
    session.write_all(&mut socket, header.as_bytes()).await?;
    if first[0] == "HEAD" {
        return Ok(());
    }
    let mut bytes = vec![0; 64 * 1024];
    while position <= end && !session.stop.is_cancelled() {
        let count = (bytes.len() as u64).min(end - position + 1) as usize;
        // The file/HTTP reader and its lock are synchronous. Reuse the buffer
        // across chunks without blocking the player's single I/O thread.
        let source = session.clone();
        let (buffer, n) = tokio::task::spawn_blocking(move || {
            let n = source
                .reader
                .lock()
                .map_err(|_| std::io::Error::other("media lock"))?
                .read_at(position, &mut bytes[..count])
                .map_err(|_| std::io::Error::other("media read"))?;
            Ok::<_, std::io::Error>((bytes, n))
        })
        .await??;
        bytes = buffer;
        if n == 0 {
            return Err(std::io::Error::other("unexpected media EOF"));
        }
        session.write_all(&mut socket, &bytes[..n]).await?;
        position = position
            .checked_add(n as u64)
            .ok_or_else(|| std::io::Error::other("media offset"))?;
    }
    Ok(())
}

async fn accept_connections(listener: tokio::net::TcpListener, session: Arc<Session>) {
    loop {
        let accepted = tokio::select! {
            biased;
            _ = session.stop.cancelled() => break,
            result = listener.accept() => result,
        };
        let (socket, address) = match accepted {
            Ok(pair) => pair,
            // A seek can abandon one connection while others are still active.
            Err(e) => match e.kind() {
                ErrorKind::Interrupted
                | ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionReset => continue,
                _ => break,
            },
        };
        if !address.ip().is_loopback() {
            continue;
        }
        // Pending headers and streaming responses share both limits. Dropping
        // the task releases both permits, including when the runtime stops.
        let Ok(local) = session.sockets.clone().try_acquire_owned() else {
            continue;
        };
        let Ok(global) = GLOBAL_SOCKETS.try_acquire() else {
            continue;
        };
        let session = session.clone();
        tokio::spawn(async move {
            let _permits = (local, global);
            tokio::select! {
                biased;
                _ = session.stop.cancelled() => (),
                _ = serve(socket, &session) => (),
            }
        });
    }
}

#[derive(Deserialize)]
struct OpenRequest {
    url: String,
    #[serde(default)]
    key: String,
}
fn open(request: OpenRequest) -> Result<serde_json::Value, OpenError> {
    let source = Box::new(Source::open(request.url)?);
    let cancelled = source.cancelled.clone();
    let last_error = source.last_error.clone();
    let reader = if request.key.is_empty() {
        Reader::Clear(source)
    } else {
        let key: [u8; 16] = hex::decode(&request.key)
            .ok()
            .and_then(|k| k.try_into().ok())
            .ok_or_else(|| OpenError::new("媒体密钥无效", "decrypt"))?;
        let stream = match CencStream::open(*source, key) {
            Ok(stream) => stream,
            Err(_) => {
                // The header is read through the network source: a failed read
                // there is a network problem, not a broken file.
                let fetch = last_error.lock().ok().and_then(|last| *last);
                return Err(match fetch {
                    Some(error) => OpenError::fetch(error),
                    None => OpenError::new("无法打开加密媒体，请重试或切换清晰度", "decrypt"),
                });
            }
        };
        Reader::Encrypted(Box::new(stream))
    };
    let local = |message| move |_| OpenError::new(message, "other");
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(local("无法打开本机媒体端口"))?;
    listener
        .set_nonblocking(true)
        .map_err(local("无法初始化媒体端口"))?;
    // The synchronous player ABI can be called without an ambient Tokio runtime.
    // Register before returning the URL so setup errors are visible to the caller.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(local("无法初始化媒体监听器"))?;
    let listener = {
        let _guard = runtime.enter();
        tokio::net::TcpListener::from_std(listener).map_err(local("无法注册媒体端口"))?
    };
    let authority = listener
        .local_addr()
        .map_err(local("媒体端口不可用"))?
        .to_string();
    let token = hex::encode(rand::random::<[u8; 32]>());
    let path = format!("/media/{token}");
    let url = format!("http://{authority}{path}");
    let session = Arc::new(Session {
        size: reader.size(),
        reader: Mutex::new(reader),
        stop: CancellationToken::new(),
        cancelled,
        authority,
        path,
        sockets: Arc::new(Semaphore::new(PLAYER_SOCKET_LIMIT)),
        #[cfg(test)]
        writer_waiting: AtomicBool::new(false),
    });
    sessions()
        .lock()
        .map_err(|_| OpenError::new("媒体会话不可用", "other"))?
        .insert(token.clone(), session.clone());
    let listener_session = session.clone();
    if thread::Builder::new()
        .name("media-listener".into())
        .spawn(move || runtime.block_on(accept_connections(listener, listener_session)))
        .is_err()
    {
        session.close();
        if let Ok(mut sessions) = sessions().lock() {
            sessions.remove(&token);
        }
        return Err(OpenError::new("无法启动媒体端口", "other"));
    }
    Ok(serde_json::json!({"id": token, "url": url}))
}
#[no_mangle]
pub unsafe extern "C" fn fq_desktop_media_open(request: *const c_char) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        if request.is_null() {
            return Err(OpenError::new("媒体请求无效", "other"));
        }
        let request: OpenRequest = serde_json::from_slice(CStr::from_ptr(request).to_bytes())
            .map_err(|_| OpenError::new("媒体请求无效", "other"))?;
        open(request)
    })
    .unwrap_or_else(|_| Err(OpenError::new("媒体初始化失败", "other")));
    let value = match result {
        Ok(value) => value,
        Err(error) => serde_json::json!({
            "error": error.message,
            "kind": error.kind,
            "status": error.status,
        }),
    };
    CString::new(value.to_string())
        .map(CString::into_raw)
        .unwrap_or(ptr::null_mut())
}
#[no_mangle]
pub unsafe extern "C" fn fq_desktop_media_close(id: *const c_char) {
    if id.is_null() {
        return;
    }
    if let Ok(id) = CStr::from_ptr(id).to_str() {
        let session = sessions()
            .lock()
            .ok()
            .and_then(|mut sessions| sessions.remove(id));
        if let Some(session) = session {
            session.close();
        }
    }
}
#[no_mangle]
pub unsafe extern "C" fn fq_desktop_media_free(value: *mut c_char) {
    if !value.is_null() {
        drop(CString::from_raw(value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, net::TcpStream, time::Instant};

    fn local_player() -> (CString, Arc<Session>) {
        player_for(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml").into())
    }

    fn player_for(url: String) -> (CString, Arc<Session>) {
        let opened = open(OpenRequest {
            url,
            key: String::new(),
        })
        .unwrap();
        let id = opened["id"].as_str().unwrap();
        let session = sessions().lock().unwrap()[id].clone();
        (CString::new(id).unwrap(), session)
    }

    #[track_caller]
    fn wait_until(condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !condition() {
            assert!(Instant::now() < deadline, "media worker did not respond");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn close_and_wait(id: &CStr, session: Arc<Session>) {
        let weak = Arc::downgrade(&session);
        drop(session);
        unsafe {
            fq_desktop_media_close(id.as_ptr());
            fq_desktop_media_close(id.as_ptr());
        }
        wait_until(|| weak.upgrade().is_none());
    }

    fn connect(session: &Session) -> TcpStream {
        let stream = TcpStream::connect(&session.authority).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
    }

    fn assert_disconnected(mut stream: TcpStream) {
        match stream.read(&mut [0; 1]) {
            Ok(n) => assert_eq!(n, 0),
            Err(e) => assert!(
                matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                ),
                "{e}"
            ),
        }
    }

    #[test]
    fn idle_listener_exits_without_another_connection() {
        for _ in 0..4 {
            let (id, session) = local_player();
            close_and_wait(&id, session);
        }
    }

    #[tokio::test]
    async fn header_limit_includes_the_terminator() {
        let mut request = vec![b'x'; 16 * 1024 - 4];
        request.extend_from_slice(b"\r\n\r\n");
        assert_eq!(read_header(request.as_slice()).await.unwrap(), request);
        request.insert(0, b'x');
        assert_eq!(
            read_header(request.as_slice()).await.unwrap_err().kind(),
            ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn closing_an_incomplete_request_leaves_other_players_running() {
        let (first_id, first) = local_player();
        let (second_id, second) = local_player();
        let mut incomplete = connect(&first);
        incomplete.write_all(b"GET ").unwrap();
        wait_until(|| first.sockets.available_permits() < PLAYER_SOCKET_LIMIT);
        close_and_wait(&first_id, first);
        assert_disconnected(incomplete);

        let mut stream = connect(&second);
        write!(
            stream,
            "GET {} HTTP/1.1\r\nHost: {}\r\nRange: bytes=1-16\r\n\r",
            second.path, second.authority
        )
        .unwrap();
        wait_until(|| second.sockets.available_permits() < PLAYER_SOCKET_LIMIT);
        stream.write_all(b"\n").unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        assert!(response.starts_with(b"HTTP/1.1 206 "));
        let header_end = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert_eq!(
            &response[header_end..],
            &include_bytes!("../Cargo.toml")[1..17]
        );
        close_and_wait(&second_id, second);
    }

    #[test]
    fn close_interrupts_a_writer_when_the_client_stops_reading() {
        use tokio::net::TcpSocket;

        // Use the running test binary as a large local file, without a temp fixture.
        let path = std::env::current_exe().unwrap();
        let (id, session) = player_for(path.to_str().unwrap().into());
        let mut client = connect(&session);
        TcpSocket::from_std_stream(client.try_clone().unwrap())
            .set_recv_buffer_size(4096)
            .unwrap();
        write!(
            client,
            "GET {} HTTP/1.1\r\nHost: {}\r\n\r\n",
            session.path, session.authority
        )
        .unwrap();
        let mut prefix = [0; 512];
        client.read_exact(&mut prefix).unwrap();
        assert!(prefix.starts_with(b"HTTP/1.1 200 "));
        assert!(prefix.windows(4).any(|w| w == b"\r\n\r\n"));
        wait_until(|| session.writer_waiting.load(Ordering::Acquire));
        // The worker must exit before its 3s write timeout, with the client still open.
        close_and_wait(&id, session);
        drop(client);
    }

    #[test]
    fn full_player_reuses_a_slot_after_an_incomplete_request_disconnects() {
        let (id, session) = local_player();
        let mut pending: Vec<_> = (0..8).map(|_| connect(&session)).collect();
        let count = || PLAYER_SOCKET_LIMIT - session.sockets.available_permits();
        wait_until(|| count() == 8);
        assert_disconnected(connect(&session));
        assert_eq!(count(), 8);

        drop(pending.pop().unwrap());
        wait_until(|| count() == 7);
        let mut stream = connect(&session);
        write!(
            stream,
            "GET {} HTTP/1.1\r\nHost: {}\r\nRange: bytes=0-7\r\n\r\n",
            session.path, session.authority
        )
        .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        assert!(response.starts_with(b"HTTP/1.1 206 "));
        assert!(response.ends_with(&include_bytes!("../Cargo.toml")[..8]));
        wait_until(|| count() == 7);
        close_and_wait(&id, session);
    }

    #[test]
    fn range_contract() {
        assert_eq!(parse_range(None, 100), Ok((0, 99, false)));
        assert_eq!(parse_range(Some("bytes=10-19"), 100), Ok((10, 19, true)));
        assert_eq!(parse_range(Some("bytes=90-"), 100), Ok((90, 99, true)));
        assert_eq!(parse_range(Some("bytes=-8"), 100), Ok((92, 99, true)));
        for bad in ["bytes=100-", "bytes=9-2", "bytes=0-1,4-5", "bytes=-0"] {
            assert!(parse_range(Some(bad), 100).is_err());
        }
    }

    fn mp4_box(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(typ);
        out.extend_from_slice(payload);
        out
    }

    fn build_cenc_mp4(
        key: &[u8; 16],
        samples: &[&[u8]],
        clear_head: Option<u16>,
    ) -> (Vec<u8>, usize) {
        use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
        let cipher = aes::Aes128::new_from_slice(key).unwrap();
        let ctr_xor = |iv: &[u8; 8], data: &mut [u8]| {
            let mut counter = [0u8; 16];
            counter[..8].copy_from_slice(iv);
            for (blk_idx, chunk) in data.chunks_mut(16).enumerate() {
                counter[8..16].copy_from_slice(&(blk_idx as u64).to_be_bytes());
                let mut ks = GenericArray::clone_from_slice(&counter);
                cipher.encrypt_block(&mut ks);
                for (b, k) in chunk.iter_mut().zip(ks.iter()) {
                    *b ^= *k;
                }
            }
        };

        let mut mdat_payload = Vec::new();
        let mut senc_payload = Vec::new();
        let flags: u32 = if clear_head.is_some() { 2 } else { 0 };
        senc_payload.extend_from_slice(&flags.to_be_bytes());
        senc_payload.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        let mut stsz_payload = vec![0u8; 8];
        stsz_payload.extend_from_slice(&(samples.len() as u32).to_be_bytes());

        for (i, sample) in samples.iter().enumerate() {
            let iv = [0x10 + i as u8; 8];
            let mut buf = sample.to_vec();
            senc_payload.extend_from_slice(&iv);
            if let Some(head) = clear_head {
                let enc_len = buf.len() - head as usize;
                ctr_xor(&iv, &mut buf[head as usize..]);
                senc_payload.extend_from_slice(&1u16.to_be_bytes());
                senc_payload.extend_from_slice(&head.to_be_bytes());
                senc_payload.extend_from_slice(&(enc_len as u32).to_be_bytes());
            } else {
                ctr_xor(&iv, &mut buf);
            }
            stsz_payload.extend_from_slice(&(buf.len() as u32).to_be_bytes());
            mdat_payload.extend_from_slice(&buf);
        }

        let mut tenc = vec![0u8; 24];
        tenc[6] = 1;
        tenc[7] = 8;
        tenc[8..24].copy_from_slice(&[0xAB; 16]);
        let schi = mp4_box(b"schi", &mp4_box(b"tenc", &tenc));
        let mut schm_body = Vec::new();
        schm_body.extend_from_slice(&0u32.to_be_bytes());
        schm_body.extend_from_slice(b"cenc");
        schm_body.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        let sinf = mp4_box(
            b"sinf",
            &[
                mp4_box(b"frma", b"hvc1"),
                mp4_box(b"schm", &schm_body),
                schi,
            ]
            .concat(),
        );
        let mut encv_body = vec![0u8; 78];
        encv_body[6..8].copy_from_slice(&1u16.to_be_bytes());
        encv_body.extend_from_slice(&sinf);
        let encv = mp4_box(b"encv", &encv_body);
        let mut stsd_body = vec![0u8; 4];
        stsd_body.extend_from_slice(&1u32.to_be_bytes());
        stsd_body.extend_from_slice(&encv);
        let stsd = mp4_box(b"stsd", &stsd_body);

        let stsz = mp4_box(b"stsz", &stsz_payload);
        let mut stsc_body = vec![0u8; 4];
        stsc_body.extend_from_slice(&1u32.to_be_bytes());
        stsc_body.extend_from_slice(&1u32.to_be_bytes());
        stsc_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        stsc_body.extend_from_slice(&1u32.to_be_bytes());
        let stsc = mp4_box(b"stsc", &stsc_body);
        let senc = mp4_box(b"senc", &senc_payload);

        let url_box = mp4_box(b"url ", &1u32.to_be_bytes());
        let mut dref_body = vec![0u8; 4];
        dref_body.extend_from_slice(&1u32.to_be_bytes());
        dref_body.extend_from_slice(&url_box);
        let dinf = mp4_box(b"dinf", &mp4_box(b"dref", &dref_body));

        let ftyp = mp4_box(b"ftyp", b"isom\x00\x00\x02\x00isom");
        let make_moov = |mdat_data_off: u32| {
            let mut stco_body = vec![0u8; 4];
            stco_body.extend_from_slice(&1u32.to_be_bytes());
            stco_body.extend_from_slice(&mdat_data_off.to_be_bytes());
            let stco = mp4_box(b"stco", &stco_body);
            let stbl = mp4_box(
                b"stbl",
                &[stsd.clone(), stsz.clone(), stsc.clone(), stco, senc.clone()].concat(),
            );
            let minf = mp4_box(b"minf", &[dinf.clone(), stbl].concat());
            let mdia = mp4_box(b"mdia", &minf);
            let trak = mp4_box(b"trak", &mdia);
            mp4_box(b"moov", &trak)
        };
        let moov0 = make_moov(0);
        let mdat_data_off = ftyp.len() + moov0.len() + 8;
        let moov = make_moov(mdat_data_off as u32);
        let mdat = mp4_box(b"mdat", &mdat_payload);
        ([ftyp, moov, mdat].concat(), mdat_data_off)
    }

    #[test]
    fn desktop_media_c_abi_streams_decrypted_cenc_mp4_over_loopback() {
        let key = [0x42u8; 16];
        let key_hex = hex::encode(key);
        let s1 = b"first sample plaintext bytes 0123456789abcdef!";
        let s2 = b"second sample plaintext payload spanning multiple AES blocks 0123456789ABCDEF";
        let expected_mdat = [s1.as_slice(), s2.as_slice()].concat();

        for (label, clear_head) in [("full", None), ("subsample", Some(8))] {
            let (encrypted, mdat_off) = build_cenc_mp4(&key, &[s1, s2], clear_head);
            assert_ne!(&encrypted[mdat_off..], expected_mdat.as_slice());

            let tmp = std::env::temp_dir().join(format!(
                "fqapi-desktop-media-{label}-{}.mp4",
                std::process::id()
            ));
            std::fs::write(&tmp, &encrypted).unwrap();
            let req = CString::new(
                serde_json::json!({ "url": tmp.to_string_lossy(), "key": key_hex }).to_string(),
            )
            .unwrap();
            let raw = unsafe { fq_desktop_media_open(req.as_ptr()) };
            assert!(!raw.is_null());
            let resp: serde_json::Value =
                serde_json::from_str(unsafe { CStr::from_ptr(raw) }.to_str().unwrap()).unwrap();
            unsafe { fq_desktop_media_free(raw) };
            assert!(resp.get("error").is_none(), "{label}: open failed: {resp}");

            let id = resp["id"].as_str().unwrap();
            let url = resp["url"].as_str().unwrap();
            let parsed = url::Url::parse(url).unwrap();
            let authority = format!("{}:{}", parsed.host_str().unwrap(), parsed.port().unwrap());
            let http_get = |range: Option<&str>| -> (u16, Vec<u8>) {
                let mut stream = TcpStream::connect(&authority).unwrap();
                write!(
                    stream,
                    "GET {} HTTP/1.1\r\nHost: {authority}\r\n",
                    parsed.path()
                )
                .unwrap();
                if let Some(r) = range {
                    write!(stream, "Range: {r}\r\n").unwrap();
                }
                stream.write_all(b"\r\n").unwrap();
                let mut raw_resp = Vec::new();
                stream.read_to_end(&mut raw_resp).unwrap();
                let split = raw_resp
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .expect("http header split");
                let head = std::str::from_utf8(&raw_resp[..split]).unwrap();
                let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
                (status, raw_resp[split + 4..].to_vec())
            };

            let (status, body) = http_get(None);
            assert_eq!(status, 200);
            assert_eq!(body.len(), encrypted.len());
            assert_eq!(
                &body[mdat_off..],
                expected_mdat.as_slice(),
                "{label} full GET"
            );
            assert!(
                !crate::cenc::mp4_needs_cenc_decrypt(&body),
                "{label} cleared encv"
            );

            let range_start = mdat_off + s1.len() - 10;
            let range_end = mdat_off + s1.len() + 20;
            let (status, slice) = http_get(Some(&format!("bytes={range_start}-{range_end}")));
            assert_eq!(status, 206);
            assert_eq!(
                slice.as_slice(),
                &expected_mdat[(range_start - mdat_off)..=(range_end - mdat_off)],
                "{label} partial Range"
            );

            let id_c = CString::new(id).unwrap();
            unsafe { fq_desktop_media_close(id_c.as_ptr()) };
            let _ = std::fs::remove_file(&tmp);
        }

        // Fragmented MP4 (`moof`) must fail closed.
        let frag = [mp4_box(b"ftyp", b"isom"), mp4_box(b"moof", &[0u8; 16])].concat();
        let tmp =
            std::env::temp_dir().join(format!("fqapi-desktop-frag-{}.mp4", std::process::id()));
        std::fs::write(&tmp, &frag).unwrap();
        let req = CString::new(
            serde_json::json!({ "url": tmp.to_string_lossy(), "key": key_hex }).to_string(),
        )
        .unwrap();
        let raw = unsafe { fq_desktop_media_open(req.as_ptr()) };
        let resp: serde_json::Value =
            serde_json::from_str(unsafe { CStr::from_ptr(raw) }.to_str().unwrap()).unwrap();
        unsafe { fq_desktop_media_free(raw) };
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(resp["kind"], "decrypt", "fragmented MP4 must fail closed");
    }
}
