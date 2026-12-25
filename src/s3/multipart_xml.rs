//! S3 Multipart Upload XML builders and `<CompleteMultipartUpload>` parser.
//! Pure free functions + data carriers (no classes, no external XML crates).

use super::iso8601_millis;
use super::xml::escape;

const NS: &str = "http://s3.amazonaws.com/doc/2006-03-01/";
const XML_DECL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>"#;

/// Metadata for one uploaded part (returned by ListParts).
#[derive(Debug, Clone)]
pub struct PartInfo {
    pub part_number: u32,
    pub etag: String,
    pub size: u64,
    pub last_modified_ms: i64,
}

/// Metadata for one in-progress multipart upload (returned by ListMultipartUploads).
#[derive(Debug, Clone)]
pub struct UploadInfo {
    pub key: String,
    pub upload_id: String,
    pub initiated_ms: i64,
}

/// One `<Part>` element parsed from a `CompleteMultipartUpload` request body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedPart {
    pub part_number: u32,
    pub etag: String,
}

/// `POST /{bucket}/{key}?uploads` XML response.
pub fn initiate_result(bucket: &str, key: &str, upload_id: &str) -> String {
    format!(
        "{XML_DECL}<InitiateMultipartUploadResult xmlns=\"{NS}\">\
         <Bucket>{}</Bucket><Key>{}</Key><UploadId>{}</UploadId>\
         </InitiateMultipartUploadResult>",
        escape(bucket),
        escape(key),
        escape(upload_id)
    )
}

/// `POST /{bucket}/{key}?uploadId=ID` XML response.
pub fn complete_result(location: &str, bucket: &str, key: &str, etag: &str) -> String {
    format!(
        "{XML_DECL}<CompleteMultipartUploadResult xmlns=\"{NS}\">\
         <Location>{}</Location><Bucket>{}</Bucket><Key>{}</Key><ETag>{}</ETag>\
         </CompleteMultipartUploadResult>",
        escape(location),
        escape(bucket),
        escape(key),
        escape(etag)
    )
}

/// `GET /{bucket}/{key}?uploadId=ID` (ListParts) XML response.
pub fn list_parts_result(bucket: &str, key: &str, upload_id: &str, parts: &[PartInfo]) -> String {
    let mut out = format!(
        "{XML_DECL}<ListPartsResult xmlns=\"{NS}\">\
         <Bucket>{}</Bucket><Key>{}</Key><UploadId>{}</UploadId>\
         <StorageClass>STANDARD</StorageClass><MaxParts>1000</MaxParts>\
         <IsTruncated>false</IsTruncated>",
        escape(bucket),
        escape(key),
        escape(upload_id)
    );
    for p in parts {
        out.push_str(&format!(
            "<Part><PartNumber>{}</PartNumber><LastModified>{}</LastModified>\
             <ETag>{}</ETag><Size>{}</Size></Part>",
            p.part_number,
            iso8601_millis(p.last_modified_ms),
            escape(&p.etag),
            p.size
        ));
    }
    out.push_str("</ListPartsResult>");
    out
}

/// `GET /{bucket}?uploads` (ListMultipartUploads) XML response.
pub fn list_uploads_result(bucket: &str, prefix: &str, uploads: &[UploadInfo]) -> String {
    let mut out = format!(
        "{XML_DECL}<ListMultipartUploadsResult xmlns=\"{NS}\">\
         <Bucket>{}</Bucket><Prefix>{}</Prefix><MaxUploads>1000</MaxUploads>\
         <IsTruncated>false</IsTruncated>",
        escape(bucket),
        escape(prefix)
    );
    for u in uploads {
        out.push_str(&format!(
            "<Upload><Key>{}</Key><UploadId>{}</UploadId>\
             <StorageClass>STANDARD</StorageClass><Initiated>{}</Initiated></Upload>",
            escape(&u.key),
            escape(&u.upload_id),
            iso8601_millis(u.initiated_ms)
        ));
    }
    out.push_str("</ListMultipartUploadsResult>");
    out
}

/// Parse `<CompleteMultipartUpload>` XML (supports AWS/MinIO SDK attributes and namespace prefixes).
pub fn parse_complete_xml(raw: &[u8]) -> Result<Vec<CompletedPart>, String> {
    let text = std::str::from_utf8(raw).map_err(|_| "XML body must be UTF-8".to_string())?;
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some((_, after_open)) = find_open_tag(rest, "Part") {
        let Some((block, after_close)) = split_until_close(after_open, "Part") else {
            return Err("unclosed <Part> element".to_string());
        };
        let num_str = extract_tag(block, "PartNumber")
            .ok_or_else(|| "missing <PartNumber> in <Part>".to_string())?;
        let part_number = num_str
            .trim()
            .parse::<u32>()
            .map_err(|_| "invalid <PartNumber> integer".to_string())?;
        let raw_etag = extract_tag(block, "ETag")
            .ok_or_else(|| "missing <ETag> in <Part>".to_string())?;
        let etag = unescape_basic(raw_etag.trim());
        parts.push(CompletedPart { part_number, etag });
        rest = after_close;
    }
    if parts.is_empty() {
        return Err("CompleteMultipartUpload XML contains no <Part> elements".to_string());
    }
    Ok(parts)
}

fn matches_local_name(raw_name: &str, local: &str) -> bool {
    let bare = raw_name.rsplit_once(':').map_or(raw_name, |(_, rhs)| rhs);
    bare == local
}

fn find_open_tag<'a>(s: &'a str, local: &str) -> Option<(usize, &'a str)> {
    let mut off = 0;
    while let Some(rel) = s[off..].find('<') {
        let idx = off + rel;
        let tail = &s[idx + 1..];
        let gt = tail.find('>')?;
        let inside = tail[..gt].trim();
        if !inside.starts_with('/') && !inside.starts_with('?') && !inside.starts_with('!') && !inside.ends_with('/') {
            let name = inside.split_whitespace().next().unwrap_or("");
            if matches_local_name(name, local) {
                return Some((idx, &tail[gt + 1..]));
            }
        }
        off = idx + 1 + gt + 1;
    }
    None
}

fn split_until_close<'a>(s: &'a str, local: &str) -> Option<(&'a str, &'a str)> {
    let mut off = 0;
    while let Some(rel) = s[off..].find("</") {
        let idx = off + rel;
        let tail = &s[idx + 2..];
        let gt = tail.find('>')?;
        let name = tail[..gt].trim();
        if matches_local_name(name, local) {
            return Some((&s[..idx], &tail[gt + 1..]));
        }
        off = idx + 2 + gt + 1;
    }
    None
}

fn extract_tag<'a>(block: &'a str, local: &str) -> Option<&'a str> {
    let (_, after) = find_open_tag(block, local)?;
    let (content, _) = split_until_close(after, local)?;
    Some(content)
}

fn unescape_basic(s: &str) -> String {
    s.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_complete_xml_with_escaped_etags() {
        let body = br#"<?xml version="1.0" encoding="UTF-8"?>
        <CompleteMultipartUpload xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
            <Part><PartNumber>1</PartNumber><ETag>&quot;abc123&quot;</ETag></Part>
            <Part><PartNumber>2</PartNumber><ETag>"def456"</ETag></Part>
        </CompleteMultipartUpload>"#;
        let parts = parse_complete_xml(body).expect("parse");
        assert_eq!(
            parts,
            vec![
                CompletedPart {
                    part_number: 1,
                    etag: "\"abc123\"".to_string(),
                },
                CompletedPart {
                    part_number: 2,
                    etag: "\"def456\"".to_string(),
                },
            ]
        );
    }

    #[test]
    fn parses_namespaced_and_attributed_sdk_xml() {
        let body = br#"<s3:CompleteMultipartUpload xmlns:s3="http://s3.amazonaws.com/doc/2006-03-01/">
            <s3:Part xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
                <s3:PartNumber> 1 </s3:PartNumber>
                <s3:ETag>&quot;aaa111&quot;</s3:ETag>
            </s3:Part>
        </s3:CompleteMultipartUpload>"#;
        let parts = parse_complete_xml(body).expect("parse sdk xml");
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].part_number, 1);
        assert_eq!(parts[0].etag, r#""aaa111""#);
    }
}
