use super::*;
use axum::{body::to_bytes, extract::Request, http::StatusCode, response::IntoResponse, Router};
use std::sync::{Arc, Mutex};

const A: &str = "novel-1770000000000000000-auto-aaaaaaaaaaaaaaaa";
const B: &str = "novel-1770000001000000000-manual-bbbbbbbbbbbbbbbb";

fn config(provider: &str, endpoint: &str, prefix: &str) -> Result<Option<Remote>, String> {
    Remote::from_lookup(|k| {
        Some(
            match k {
                "NOVEL_CORE_BACKUP_PROVIDER" => provider,
                "NOVEL_CORE_BACKUP_ENDPOINT" => endpoint,
                "NOVEL_CORE_BACKUP_BUCKET" => "example-bucket",
                "NOVEL_CORE_BACKUP_USERNAME" => "fixture",
                "NOVEL_CORE_BACKUP_PASSWORD" => "fixture-password",
                "NOVEL_CORE_BACKUP_ACCESS_KEY" => "fixture-key",
                "NOVEL_CORE_BACKUP_SECRET_KEY" => "fixture-secret",
                "NOVEL_CORE_BACKUP_PREFIX" => prefix,
                _ => return None,
            }
            .to_owned(),
        )
    })
}

#[test]
fn rejects_non_https_paths_and_credential_in_url() {
    assert!(config("", "", "").unwrap().is_none());
    for (provider, url, prefix) in [
        ("webdav", "http://example.org", ""),
        ("s3", "https://example.org/sub", ""),
        ("r2", "https://example.org", "../outside"),
        ("webdav", "https://in:url@example.org", ""),
        ("webdav", "https://example.org?token=private", ""),
        ("ftp", "https://example.org", ""),
    ] {
        assert!(matches!(config(provider,url,prefix),Err(e) if e==INVALID));
    }
    let dav = config("webdav", "https://example.org/path%20name/", "daily")
        .unwrap()
        .unwrap();
    assert_eq!(
        dav.object(A).unwrap().path(),
        format!("/path%20name/daily/{A}.ncb")
    );
    for name in [
        "../other",
        "../",
        "https://example.org",
        &format!("{A}.ncb"),
    ] {
        assert!(dav.object(name).is_err());
    }
    let r2 = config("r2", "https://example.org", "daily")
        .unwrap()
        .unwrap();
    assert_ne!(r2.scope(), dav.scope());
    assert_eq!(r2.provider(), "r2");
    assert_eq!(
        r2.object(A).unwrap().path(),
        format!("/example-bucket/daily/{A}.ncb")
    );
}

#[test]
fn sigv4_matches_independent_fixture() {
    let remote = config("s3", "https://s3.example.org", "").unwrap().unwrap();
    let Auth::S3(keys) = &remote.auth else {
        panic!()
    };
    let mut url = remote.endpoint.clone();
    url.set_query(Some("list-type=2&prefix=novel-core%2F"));
    let request = keys
        .sign(
            remote.client.get(url.clone()),
            &Method::GET,
            &url,
            &crate::auth::sha256_hex(&[]),
            1767225600,
        )
        .unwrap()
        .build()
        .unwrap();
    assert_eq!(request.headers()["x-amz-date"], "20260101T000000Z");
    let header = &request.headers()[header::AUTHORIZATION];
    assert!(header.is_sensitive());
    let (credential, signed) = header.to_str().unwrap().split_once(", ").unwrap();
    let expected_scope = format!(
        "{}/20260101/{}/s3/aws4_request",
        keys.key.as_str(),
        keys.region
    );
    assert!(credential.ends_with(&expected_scope));
    assert_eq!(
        signed,
        concat!(
            "SignedHeaders=host;x-amz-content-sha256;x-amz-date, ",
            "Signature=4eea3dc4504f61c3a0f3c1a4b327c392f5320ba23494c75545fe0f97b320c29e"
        )
    );
}

#[tokio::test]
async fn webdav_round_trip_keeps_operations_in_collection() {
    let data = Arc::new(Mutex::new(Vec::new()));
    let saved = data.clone();
    let router = Router::new().fallback(move |req: Request| {
        let data = saved.clone();
        async move {
            assert!(req.headers()[header::AUTHORIZATION]
                .to_str()
                .unwrap()
                .starts_with("Basic "));
            if req.method().as_str() == "PROPFIND" {
                assert_eq!(req.uri().path(), "/novel-core/");
                assert_eq!(req.headers()["depth"], "1");
                let mut body = String::from(r#"<d:multistatus xmlns:d="DAV:">"#);
                for path in [
                    "".to_owned(),
                    "unrelated.txt".to_owned(),
                    format!("sub/{B}.ncb"),
                    format!("{A}.ncb"),
                ] {
                    body.push_str(&format!(
                        "<d:response><d:href>/novel-core/{path}</d:href>
                          <d:propstat><d:prop/><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
                        </d:response>"
                    ));
                }
                body.push_str("</d:multistatus>");
                return (StatusCode::MULTI_STATUS, body).into_response();
            }
            assert_eq!(req.uri().path(), format!("/novel-core/{A}.ncb"));
            match req.method().as_str() {
                "PUT" => {
                    assert_eq!(req.headers()[header::IF_NONE_MATCH], "*");
                    let body = to_bytes(req.into_body(), 1024).await.unwrap();
                    *data.lock().unwrap() = body.to_vec();
                    StatusCode::CREATED.into_response()
                }
                "GET" => (
                    [(header::ETAG, r#""current""#)],
                    data.lock().unwrap().clone(),
                )
                    .into_response(),
                "DELETE" => {
                    if req.headers()[header::IF_MATCH] != r#""current""# {
                        return StatusCode::PRECONDITION_FAILED.into_response();
                    }
                    data.lock().unwrap().clear();
                    StatusCode::NO_CONTENT.into_response()
                }
                _ => panic!(),
            }
        }
    });
    let (endpoint, server) = serve(router).await;
    let remote = Remote::test_webdav(&endpoint);
    let payload = b"synthetic archive".to_vec();
    remote.put(A, payload.clone()).await.unwrap();
    assert_eq!(remote.list().await.unwrap(), vec![A]);
    assert_eq!(remote.get(A).await.unwrap(), payload);
    let (bytes, tag) = remote.get_tagged(A).await.unwrap();
    assert_eq!(bytes, payload);
    assert_eq!(tag, r#""current""#);
    for invalid in ["*", r#"W/"weak""#, r#""a","b""#] {
        assert_eq!(remote.delete(A, invalid).await.unwrap_err(), NO_ETAG);
    }
    assert!(remote.delete(A, r#""changed""#).await.is_err());
    assert_eq!(remote.get(A).await.unwrap(), payload);
    remote.delete(A, &tag).await.unwrap();
    assert!(data.lock().unwrap().is_empty());
    server.abort();
}

async fn serve(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (endpoint, handle)
}

fn local_s3(endpoint: &str) -> Remote {
    let mut remote = config("s3", "https://example.org", "").unwrap().unwrap();
    remote.endpoint = Url::parse(&format!("{endpoint}/example-bucket")).unwrap();
    remote
}

#[tokio::test]
async fn s3_follows_encoded_cursor_and_filters_foreign_keys() {
    let router = Router::new().fallback(|req: Request| async move {
        assert!(req.headers()[header::AUTHORIZATION]
            .to_str()
            .unwrap()
            .starts_with("AWS4-HMAC-SHA256 "));
        assert_eq!(req.uri().path(), "/example-bucket");
        let page = match req.uri().query().unwrap() {
            "list-type=2&prefix=novel-core%2F" => format!(
                "<Contents><Key>novel-core/{A}.ncb</Key></Contents>
                 <IsTruncated>true</IsTruncated>
                 <NextContinuationToken>aa+/=&amp;*</NextContinuationToken>"
            ),
            "continuation-token=aa%2B%2F%3D%26%2A&list-type=2&prefix=novel-core%2F" => format!(
                "<Contents><Key>novel-core/{B}.ncb</Key></Contents>
                 <Contents><Key>foreign/{B}.ncb</Key></Contents>
                 <KeyCount>2</KeyCount><IsTruncated>false</IsTruncated>"
            ),
            _ => panic!(),
        };
        format!(
            r#"<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
                  {page}
               </ListBucketResult>"#
        )
    });
    let (endpoint, server) = serve(router).await;
    assert_eq!(local_s3(&endpoint).list().await.unwrap(), vec![B, A]);
    server.abort();
}

#[tokio::test]
async fn incomplete_list_redirect_and_oversized_responses_fail_closed() {
    let router = Router::new().fallback(|req: Request| async move {
        if req.method().as_str() == "PROPFIND" {
            return (
                StatusCode::MULTI_STATUS,
                r#"<multistatus xmlns="DAV:"><response>
                   <href>/novel-core/</href>
                   <status>HTTP/1.1 507 Insufficient Storage</status>
                   </response></multistatus>"#,
            )
                .into_response();
        }
        if req.uri().query().is_some() {
            return "<ListBucketResult><IsTruncated>true</IsTruncated>
                <NextContinuationToken>loop</NextContinuationToken>
                </ListBucketResult>"
                .into_response();
        }
        if req.uri().path().contains(B) {
            return vec![0u8; 16].into_response();
        }
        (
            StatusCode::FOUND,
            [(header::LOCATION, format!("/novel-core/{B}.ncb"))],
            "fixture-password",
        )
            .into_response()
    });
    let (endpoint, server) = serve(router).await;
    let dav = Remote::test_webdav(&endpoint);
    assert_eq!(dav.list().await.unwrap_err(), BAD_LIST);
    assert_eq!(local_s3(&endpoint).list().await.unwrap_err(), BAD_LIST);
    assert_eq!(
        dav.get(A).await.unwrap_err(),
        "异地存储返回异常状态 HTTP 302"
    );
    assert_eq!(dav.get_tagged(B).await.unwrap_err(), NO_ETAG);
    let res = dav
        .send(Method::GET, dav.object(B).unwrap(), vec![], None)
        .await
        .unwrap();
    assert_eq!(read_limited(res, 8).await.unwrap_err(), TOO_LARGE);
    server.abort();
}
