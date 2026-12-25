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

/// Parse `<CompleteMultipartUpload><Part><PartNumber>N</PartNumber><ETag>E</ETag></Part>...</CompleteMultipartUpload>`.
pub fn parse_complete_xml(raw: &[u8]) -> Result<Vec<CompletedPart>, String> {
    let text = std::str::from_utf8(raw).map_err(|_| "XML body must be UTF-8".to_string())?;
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<Part>") {
        let after = &rest[start + "<Part>".len()..];
        let end = after
            .find("</Part>")
            .ok_or_else(|| "unclosed <Part> element".to_string())?;
        let block = &after[..end];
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
        rest = &after[end + "</Part>".len()..];
    }
    if parts.is_empty() {
        return Err("CompleteMultipartUpload XML contains no <Part> elements".to_string());
    }
    Ok(parts)
}

fn extract_tag<'a>(block: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = block.find(&open)? + open.len();
    let e = block[s..].find(&close)?;
    Some(&block[s..s + e])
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
}
