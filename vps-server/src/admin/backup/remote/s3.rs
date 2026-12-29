//! AWS Signature Version 4 for fixed path-style, single-object requests.
//! Path components are unreserved ASCII. Query keys are sorted and encoded
//! once by the listing code before signing the exact URI passed to reqwest.
use crate::auth::sha256_hex;
use hmac::{Hmac, Mac};
use reqwest::{header, Method, RequestBuilder, Url};
use sha2::Sha256;
use zeroize::Zeroizing;

pub(super) struct Credentials {
    pub key: Zeroizing<String>,
    pub secret: Zeroizing<String>,
    pub region: String,
}

fn mac(key: &[u8], value: &str) -> Zeroizing<[u8; 32]> {
    let mut h = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    h.update(value.as_bytes());
    Zeroizing::new(h.finalize().into_bytes().into())
}

impl Credentials {
    pub(super) fn sign(
        &self,
        req: RequestBuilder,
        method: &Method,
        url: &Url,
        digest: &str,
        now: i64,
    ) -> Result<RequestBuilder, String> {
        let date = fqapi_core::timeutil::format_unix(now)
            .replace(['-', ':'], "")
            .replace(' ', "T")
            + "Z";
        let day = &date[..8];
        let host = url.host_str().ok_or(super::INVALID)?;
        let authority = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };
        let path = url.path();
        let query = url.query().unwrap_or_default();
        let signed = "host;x-amz-content-sha256;x-amz-date";
        let canonical = format!(
            "{method}\n{path}\n{query}\nhost:{authority}\nx-amz-content-sha256:{digest}\nx-amz-date:{date}\n\n{signed}\n{digest}"
        );
        let scope = format!("{day}/{}/s3/aws4_request", self.region);
        let hash = sha256_hex(canonical.as_bytes());
        let data = format!("AWS4-HMAC-SHA256\n{date}\n{scope}\n{hash}");
        let initial = Zeroizing::new(format!("AWS4{}", self.secret.as_str()));
        let daily = mac(initial.as_bytes(), day);
        let regional = mac(&daily[..], &self.region);
        let service = mac(&regional[..], "s3");
        let signing = mac(&service[..], "aws4_request");
        let signature = hex::encode(&mac(&signing[..], &data)[..]);
        let auth = Zeroizing::new(format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={signature}",
            self.key.as_str()
        ));
        let mut auth_header = header::HeaderValue::from_str(&auth).map_err(|_| super::INVALID)?;
        auth_header.set_sensitive(true);
        Ok(req
            .header("x-amz-date", date)
            .header("x-amz-content-sha256", digest)
            .header(header::AUTHORIZATION, auth_header))
    }
}
