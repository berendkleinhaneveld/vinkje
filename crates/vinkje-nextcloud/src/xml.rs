//! Reading the multistatus answer of a PROPFIND.

use quick_xml::events::Event;
use vinkje_backend::hash::{ContentHash, HashKind};
use vinkje_backend::{BackendError, Kind, RemoteId, RemoteItem, Result, http};

#[derive(Debug, Default, PartialEq)]
pub struct Entry {
    pub href: String,
    pub etag: String,
    pub last_modified: String,
    pub content_length: Option<u64>,
    pub is_folder: bool,
    pub file_id: String,
    pub size: Option<u64>,
    pub checksums: String,
}

/// ETags arrive quoted, and sometimes marked weak.
pub fn clean_etag(raw: &str) -> String {
    raw.trim().trim_start_matches("W/").trim_matches('"').to_string()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(b) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Entry {
    /// The decoded last segment of the address.
    pub fn name(&self) -> String {
        let path = self.href.trim_end_matches('/');
        percent_decode(path.rsplit('/').next().unwrap_or(""))
    }

    pub fn into_item(self, parent: RemoteId) -> Result<RemoteItem> {
        if self.file_id.is_empty() {
            return Err(BackendError::other(format!("the server gave no file id for {}", self.href)));
        }
        let name = self.name();
        let hash = best_checksum(&self.checksums);
        let kind = if self.is_folder { Kind::Folder } else { Kind::File };
        Ok(RemoteItem {
            id: RemoteId(self.file_id),
            parent,
            name,
            kind,
            size: match kind {
                Kind::File => self.content_length.or(self.size).unwrap_or(0),
                Kind::Folder => self.size.unwrap_or(0),
            },
            mtime: http::parse_http_date(&self.last_modified).unwrap_or(0),
            rev: clean_etag(&self.etag),
            hash: if kind == Kind::File { hash } else { None },
            link: None,
        })
    }
}

/// Picks the checksum Vinkje can verify from `SHA1:… MD5:…`.
fn best_checksum(raw: &str) -> Option<ContentHash> {
    let mut best: Option<(u8, ContentHash)> = None;
    for part in raw.split_whitespace() {
        let Some((algo, hex)) = part.split_once(':') else { continue };
        let (rank, kind) = match algo.to_ascii_uppercase().as_str() {
            "SHA256" => (3, HashKind::Sha256),
            "SHA1" => (2, HashKind::Sha1),
            "MD5" => (1, HashKind::Md5),
            _ => continue,
        };
        if best.as_ref().is_none_or(|(r, _)| rank > *r) {
            best = Some((rank, ContentHash::new(kind, hex)));
        }
    }
    best.map(|(_, h)| h)
}

pub fn parse_multistatus(body: &str) -> Result<Vec<Entry>> {
    let mut reader = quick_xml::Reader::from_str(body);
    let mut entries = Vec::new();
    let mut current: Option<Entry> = None;
    let mut field = String::new();
    let mut text = String::new();
    // Properties inside a propstat with a non-200 status were not found,
    // and their empty values must not overwrite anything.
    let mut propstat: Option<Entry> = None;
    let mut propstat_ok = true;
    let bad = |e: String| BackendError::other(format!("the server sent XML Vinkje cannot read: {e}"));
    loop {
        match reader.read_event().map_err(|e| bad(e.to_string()))? {
            Event::Start(e) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "response" => current = Some(Entry::default()),
                    "propstat" => {
                        propstat = Some(Entry::default());
                        propstat_ok = true;
                    }
                    "collection" => {
                        if let Some(p) = propstat.as_mut() {
                            p.is_folder = true;
                        }
                    }
                    _ => {}
                }
                field = name;
                text.clear();
            }
            Event::Empty(e) => {
                if e.local_name().as_ref() == "collection" {
                    if let Some(p) = propstat.as_mut() {
                        p.is_folder = true;
                    }
                }
            }
            Event::Text(t) => text.push_str(&t.xml10_content()),
            Event::GeneralRef(r) => {
                // Entities such as &amp; in an address arrive on their own.
                if let Some(c) = r.resolve_char_ref().map_err(|e| bad(e.to_string()))? {
                    text.push(c);
                } else {
                    match r.xml10_content().as_ref() {
                        "amp" => text.push('&'),
                        "lt" => text.push('<'),
                        "gt" => text.push('>'),
                        "quot" => text.push('"'),
                        "apos" => text.push('\''),
                        _ => {}
                    }
                }
            }
            Event::CData(t) => text.push_str(&t.xml10_content()),
            Event::End(e) => {
                let name = e.local_name().as_ref().to_string();
                let value = text.trim().to_string();
                match name.as_str() {
                    "href" if field == "href" => {
                        if let Some(c) = current.as_mut() {
                            if c.href.is_empty() {
                                c.href = value;
                            }
                        }
                    }
                    "status" => propstat_ok = value.contains(" 200"),
                    "propstat" => {
                        if let (Some(c), Some(p), true) = (current.as_mut(), propstat.take(), propstat_ok) {
                            if !p.etag.is_empty() {
                                c.etag = p.etag;
                            }
                            if !p.last_modified.is_empty() {
                                c.last_modified = p.last_modified;
                            }
                            if !p.file_id.is_empty() {
                                c.file_id = p.file_id;
                            }
                            if !p.checksums.is_empty() {
                                c.checksums = p.checksums;
                            }
                            c.content_length = p.content_length.or(c.content_length);
                            c.size = p.size.or(c.size);
                            c.is_folder |= p.is_folder;
                        }
                    }
                    "response" => {
                        if let Some(c) = current.take() {
                            entries.push(c);
                        }
                    }
                    _ => {
                        if let Some(p) = propstat.as_mut() {
                            if field == name {
                                match name.as_str() {
                                    "getetag" => p.etag = value,
                                    "getlastmodified" => p.last_modified = value,
                                    "getcontentlength" => p.content_length = value.parse().ok(),
                                    "fileid" => p.file_id = value,
                                    "size" => p.size = value.parse().ok(),
                                    "checksum" => {
                                        if !p.checksums.is_empty() {
                                            p.checksums.push(' ');
                                        }
                                        p.checksums.push_str(&value);
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                text.clear();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns" xmlns:oc="http://owncloud.org/ns" xmlns:nc="http://nextcloud.org/ns">
 <d:response>
  <d:href>/remote.php/dav/files/beer/Docs/</d:href>
  <d:propstat>
   <d:prop>
    <d:getlastmodified>Fri, 01 Jan 2027 09:35:47 GMT</d:getlastmodified>
    <d:getetag>&quot;66f0a1&quot;</d:getetag>
    <d:resourcetype><d:collection/></d:resourcetype>
    <oc:fileid>12</oc:fileid>
    <oc:size>2048</oc:size>
   </d:prop>
   <d:status>HTTP/1.1 200 OK</d:status>
  </d:propstat>
  <d:propstat>
   <d:prop><d:getcontentlength/><oc:checksums/></d:prop>
   <d:status>HTTP/1.1 404 Not Found</d:status>
  </d:propstat>
 </d:response>
 <d:response>
  <d:href>/remote.php/dav/files/beer/Docs/R%26D%20plan%20%c3%bc.txt</d:href>
  <d:propstat>
   <d:prop>
    <d:getlastmodified>Fri, 01 Jan 2027 09:35:47 GMT</d:getlastmodified>
    <d:getetag>"abc123"</d:getetag>
    <d:getcontentlength>2048</d:getcontentlength>
    <d:resourcetype/>
    <oc:fileid>13</oc:fileid>
    <oc:size>2048</oc:size>
    <oc:checksums><oc:checksum>MD5:AA SHA1:BBCC</oc:checksum></oc:checksums>
   </d:prop>
   <d:status>HTTP/1.1 200 OK</d:status>
  </d:propstat>
 </d:response>
</d:multistatus>"#;

    #[test]
    fn reads_a_folder_and_a_file() {
        let entries = parse_multistatus(SAMPLE).unwrap();
        assert_eq!(entries.len(), 2);
        let folder = entries.into_iter().map(|e| e.into_item(RemoteId::new("p")).unwrap()).collect::<Vec<_>>();
        assert_eq!((folder[0].name.as_str(), folder[0].kind, folder[0].size, folder[0].rev.as_str(), folder[0].id.as_str()), ("Docs", Kind::Folder, 2048, "66f0a1", "12"));
        let file = &folder[1];
        assert_eq!(file.name, "R&D plan ü.txt");
        assert_eq!((file.kind, file.size, file.rev.as_str(), file.mtime), (Kind::File, 2048, "abc123", 1798796147));
        assert_eq!(file.hash, Some(ContentHash::new(HashKind::Sha1, "bbcc")));
    }

    #[test]
    fn etags_lose_their_quotes() {
        assert_eq!(clean_etag("\"abc\""), "abc");
        assert_eq!(clean_etag("W/\"abc\""), "abc");
    }
}
