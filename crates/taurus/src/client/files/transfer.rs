//! Use the signed URL only for the corresponding request. Never send the
//! runtime JWT to HTTP endpoints or include signed URLs in error messages.
use super::{
    Conflict, Entry, FileMetadata, Json, Result, Session, Target, error, reference, strategy, wire,
};
use reqwest::{Body, Client, ClientBuilder, Response, Url, header, redirect};
use serde::Deserialize;
use std::{net::IpAddr, time::Duration};

const MAX_INLINE: usize = 1024 * 1024;
const MAX_RECEIPT: usize = 64 * 1024;

pub(super) fn client_builder() -> ClientBuilder {
    Client::builder()
        .redirect(redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
}

fn checked(response: reqwest::Result<Response>) -> Result<Response> {
    let response = response.map_err(|_| error("File transfer failed."))?;
    if !response.status().is_success() {
        return Err(error(format!(
            "File transfer returned HTTP {}.",
            response.status().as_u16()
        )));
    }
    Ok(response)
}

async fn bounded(mut response: Response, limit: usize, message: &'static str) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|size| size > limit as u64)
    {
        return Err(error(message));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| error("Incomplete file transfer."))?
    {
        if chunk.len() > limit - bytes.len() {
            return Err(error(message));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[derive(Deserialize)]
struct Receipt {
    id: i64,
    file_name: String,
    content_type: String,
    byte_size: i64,
    checksum: String,
    expires_at: Option<Json>,
}

impl Receipt {
    fn into_reference(self, expected: i64) -> Result<Json> {
        if self.id != expected || self.id <= 0 || self.byte_size < 0 {
            return Err(error("Storage returned inconsistent upload metadata."));
        }
        let expires_at = match self.expires_at {
            None => None,
            Some(Json::String(value)) => Some(
                chrono::DateTime::parse_from_rfc3339(&value)
                    .map_err(|_| error("Invalid file expiry."))?
                    .timestamp_millis(),
            ),
            Some(value) => Some(
                value
                    .as_i64()
                    .ok_or_else(|| error("Invalid file expiry."))?,
            ),
        };
        Ok(reference(FileMetadata {
            id: self.id,
            file_name: self.file_name,
            content_type: self.content_type,
            byte_size: self.byte_size,
            checksum: self.checksum,
            expires_at,
            ..Default::default()
        }))
    }
}

fn split_path(path: &str) -> Result<(&str, &str)> {
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    if matches!(name.trim(), "" | "." | "..") || name.contains('\\') {
        return Err(error("A file path must end with a filename."));
    }
    Ok((parent, name))
}

impl Session<'_> {
    pub(super) async fn upload(
        &self,
        path: &str,
        content_type: String,
        body: Body,
        length: Option<u64>,
        conflict: Conflict,
    ) -> Result<Json> {
        let (folder, name) = split_path(path)?;
        let mime = header::HeaderValue::from_str(&content_type)
            .map_err(|_| error("Invalid file content type."))?;
        let upload = self
            .request_upload(wire::FileUploadUrlRequest {
                file_name: name.into(),
                folder_path: folder.into(),
                content_type,
                on_conflict: strategy(conflict),
                ..Default::default()
            })
            .await?;
        let mut request = self
            .service
            .http
            .put(&upload.url)
            .header(header::CONTENT_TYPE, mime)
            .body(body);
        if let Some(len) = length {
            request = request.header(header::CONTENT_LENGTH, len);
        }
        let response = checked(request.send().await)?;
        let bytes = bounded(response, MAX_RECEIPT, "Oversized storage receipt.").await?;
        serde_json::from_slice::<Receipt>(&bytes)
            .map_err(|_| error("Invalid storage receipt."))?
            .into_reference(upload.id)
    }

    pub(super) async fn read(&self, id: i64, json: bool) -> Result<Json> {
        const LIMIT: &str = "Text and JSON files may contain at most 1 MiB.";
        let download = self.download_url(id).await?;
        let file = download
            .file
            .ok_or_else(|| error("Missing download metadata."))?;
        if file.byte_size > MAX_INLINE as i64 {
            return Err(error(LIMIT));
        }
        let response = checked(self.service.http.get(download.url).send().await)?;
        let bytes = bounded(response, MAX_INLINE, LIMIT).await?;
        if json {
            serde_json::from_slice::<Json>(&bytes)
                .ok()
                .filter(Json::is_object)
                .ok_or_else(|| error("The selected file must contain a valid JSON object."))
        } else {
            String::from_utf8(bytes)
                .map(Json::String)
                .map_err(|_| error("The file is not valid UTF-8."))
        }
    }

    pub(super) async fn copy(
        &self,
        id: i64,
        mut destination: String,
        conflict: Conflict,
    ) -> Result<Json> {
        let download = self.download_url(id).await?;
        let file = download
            .file
            .ok_or_else(|| error("Missing copy source metadata."))?;
        if destination.ends_with('/')
            || matches!(
                self.lookup(Target::Path(destination.clone())).await?,
                Some(Entry::Folder(_))
            )
        {
            destination = format!("{}/{}", destination.trim_end_matches('/'), file.file_name);
        }
        let response = checked(self.service.http.get(download.url).send().await)?;
        let length =
            u64::try_from(file.byte_size).map_err(|_| error("Invalid copy source size."))?;
        self.upload(
            &destination,
            file.content_type,
            Body::wrap_stream(response.bytes_stream()),
            Some(length),
            conflict,
        )
        .await
    }

    pub(super) async fn fetch(&self, raw: String, name: Option<String>) -> Result<Json> {
        let url = parse_public_url(&raw)?;
        let host = url.host_str().ok_or_else(|| error("Missing URL host."))?;
        let port = url
            .port_or_known_default()
            .ok_or_else(|| error("Missing URL port."))?;
        // Resolve once, verify every address and pin the result for this request.
        // No proxies, credentials or automatic redirects on user-provided URLs.
        let addresses: Vec<_> = tokio::net::lookup_host((host.trim_matches(['[', ']']), port))
            .await
            .map_err(|_| error("Cannot resolve the file URL."))?
            .collect();
        if addresses.is_empty() || addresses.iter().any(|a| !public_address(a.ip())) {
            return Err(error("Only public download addresses are allowed."));
        }
        let http = client_builder()
            .resolve_to_addrs(host, &addresses)
            .build()
            .map_err(|_| error("Cannot initialize the download client."))?;
        let name = match name {
            Some(name) => name,
            None => suggested_name(&url)?,
        };
        split_path(&name)?;
        let response = checked(http.get(url).send().await)?;
        let mime = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let length = response.content_length();
        self.upload(
            &name,
            mime,
            Body::wrap_stream(response.bytes_stream()),
            length,
            Conflict::Rename,
        )
        .await
    }
}

fn parse_public_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| error("Invalid file URL."))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(error(
            "Use a direct HTTP(S) URL without embedded credentials.",
        ));
    }
    Ok(url)
}

fn suggested_name(url: &Url) -> Result<String> {
    let raw = url
        .path_segments()
        .and_then(|mut segments| segments.rfind(|s| !s.is_empty()))
        .unwrap_or("download");
    let name = percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .map_err(|_| error("Invalid URL filename."))?;
    if name.contains(['/', '\\', '\0']) || matches!(name.trim(), "" | "." | "..") {
        return Err(error("Supply a destination filename."));
    }
    Ok(name.into_owned())
}

fn public_address(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            !(v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_documentation()
                || a == 0
                || a >= 224
                || (a == 100 && (64..128).contains(&b))
                || (a == 198 && (b == 18 || b == 19))
                || (a == 192 && b == 0 && c == 0))
        }
        IpAddr::V6(v) => {
            let [a, b, ..] = v.segments();
            // Global unicast only. Exclude transition and documentation ranges.
            (0x2000..0x4000).contains(&a)
                && a != 0x2002
                && !(a == 0x2001 && (b < 0x200 || b == 0xdb8))
                && a != 0x3fff
        }
    }
}

#[cfg(test)]
mod tests;
