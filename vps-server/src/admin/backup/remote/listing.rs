use super::{read_limited, timestamp, Auth, Remote, BAD_LIST, MAX_XML};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use reqwest::{Method, Url};
use roxmltree::{Document, Node, ParsingOptions};
use std::{collections::BTreeSet, time::Duration};

const QUERY: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'~')
    .remove(b'.');
const MAX_PAGES: usize = 10;
const MAX_ENTRIES: usize = 10_000;
const DAV_QUERY: &[u8] =
    br#"<d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/></d:prop></d:propfind>"#;

type Names = BTreeSet<String>;

fn xml(data: &[u8]) -> Result<Document<'_>, String> {
    let text = std::str::from_utf8(data).map_err(|_| BAD_LIST)?;
    Document::parse_with_options(
        text,
        ParsingOptions {
            nodes_limit: 100_000,
            ..Default::default()
        },
    )
    .map_err(|_| BAD_LIST.to_owned())
}

fn field<'a>(node: Node<'a, '_>, tag: &str) -> Result<&'a str, String> {
    let mut matches = node.children().filter(|n| n.has_tag_name(tag));
    let first = matches.next().ok_or(BAD_LIST)?;
    if matches.next().is_some() || first.children().any(|n| n.is_element()) {
        return Err(BAD_LIST.into());
    }
    first.text().ok_or(BAD_LIST.into())
}

fn collect(names: &mut Names, relative: &str) -> Result<(), String> {
    if let Some(name) = relative
        .strip_suffix(".ncb")
        .filter(|name| timestamp(name).is_some())
    {
        if !names.insert(name.to_owned()) || names.len() > MAX_ENTRIES {
            return Err(BAD_LIST.into());
        }
    }
    Ok(())
}

fn dav_listing(base: &Url, data: &[u8]) -> Result<Names, String> {
    let doc = xml(data)?;
    let root = doc.root_element();
    if !root.has_tag_name(("DAV:", "multistatus")) {
        return Err(BAD_LIST.into());
    }
    let mut names = Names::new();
    for row in root
        .children()
        .filter(|n| n.has_tag_name(("DAV:", "response")))
    {
        // A 207 status alone does not mean every object was listed successfully.
        let mut statuses = row
            .descendants()
            .filter(|n| n.has_tag_name(("DAV:", "status")))
            .peekable();
        if statuses.peek().is_none()
            || statuses.any(|s| s.text().and_then(|t| t.split_whitespace().nth(1)) != Some("200"))
        {
            return Err(BAD_LIST.into());
        }
        let href = field(row, "href")?;
        let url = base.join(href).map_err(|_| BAD_LIST)?;
        if url.origin() != base.origin()
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(BAD_LIST.into());
        }
        if row
            .descendants()
            .any(|n| n.has_tag_name(("DAV:", "collection")))
        {
            continue;
        }
        if let Some(relative) = url.path().strip_prefix(base.path()) {
            collect(&mut names, relative)?;
        }
    }
    Ok(names)
}

fn s3_page(data: &[u8], prefix: &str, names: &mut Names) -> Result<Option<String>, String> {
    let doc = xml(data)?;
    let root = doc.root_element();
    if !root.has_tag_name("ListBucketResult") {
        return Err(BAD_LIST.into());
    }
    let mut count = 0;
    for row in root.children().filter(|n| n.has_tag_name("Contents")) {
        count += 1;
        if let Some(relative) = field(row, "Key")?.strip_prefix(prefix) {
            collect(names, relative)?;
        }
    }
    if root.children().any(|n| n.has_tag_name("KeyCount"))
        && field(root, "KeyCount")?.parse::<usize>() != Ok(count)
    {
        return Err(BAD_LIST.into());
    }
    match field(root, "IsTruncated")? {
        "false" => Ok(None),
        "true" => {
            let token = field(root, "NextContinuationToken")?;
            if token.is_empty() || token.len() > 8192 {
                return Err(BAD_LIST.into());
            }
            Ok(Some(token.to_owned()))
        }
        _ => Err(BAD_LIST.into()),
    }
}

impl Remote {
    pub(in crate::admin) async fn list(&self) -> Result<Vec<String>, String> {
        let names = tokio::time::timeout(Duration::from_secs(45), self.list_all())
            .await
            .map_err(|_| "读取异地备份列表超时")??;
        Ok(names.into_iter().rev().collect())
    }

    async fn list_all(&self) -> Result<Names, String> {
        if matches!(self.auth, Auth::Dav { .. }) {
            let method = Method::from_bytes(b"PROPFIND").expect("static method");
            let response = self
                .send(method, self.endpoint.clone(), DAV_QUERY.to_vec(), None)
                .await?;
            let data = read_limited(response, MAX_XML).await?;
            return dav_listing(&self.endpoint, &data);
        }
        let mut names = Names::new();
        let mut cursor = String::new();
        let mut tokens = BTreeSet::new();
        for _ in 0..MAX_PAGES {
            let mut url = self.endpoint.clone();
            url.set_query(Some(&format!(
                "{cursor}list-type=2&prefix={}",
                utf8_percent_encode(&self.prefix, QUERY)
            )));
            let response = self.send(Method::GET, url, vec![], None).await?;
            let data = read_limited(response, MAX_XML).await?;
            let Some(token) = s3_page(&data, &self.prefix, &mut names)? else {
                return Ok(names);
            };
            cursor = format!("continuation-token={}&", utf8_percent_encode(&token, QUERY));
            if !tokens.insert(token) {
                return Err(BAD_LIST.into());
            }
        }
        // Never run retention against a partial listing.
        Err(BAD_LIST.into())
    }
}
