use crate::{Arguments, destination, render::Page};
use anyhow::{Result, anyhow, bail, ensure};
use reqwest::{
    Client, Response, StatusCode,
    header::{ACCEPT, ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_TYPE, LOCATION},
};
use std::sync::{Arc, Mutex};
use url::Url;

const MAX_REDIRECTS: usize = 5;
const MAX_BYTES: usize = 2 * 1024 * 1024;

pub async fn fetch(request: Arguments) -> Result<Page> {
    let client = Client::builder()
        .dns_resolver(Arc::new(destination::PublicDns))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .pool_max_idle_per_host(0)
        .user_agent(concat!("Proteus-web-fetch/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| anyhow!("could not initialize HTTP client"))?;
    read(request, |url| async {
        let response = client.get(url)
            .header(ACCEPT, "text/html, text/plain, text/markdown, application/json, application/xml, application/xhtml+xml")
            .header(ACCEPT_ENCODING, "identity")
            .send().await
            .map_err(|_| anyhow!("could not retrieve a public document"))?;
        ensure!(response.remote_addr().is_some_and(|peer| destination::public(peer.ip())),
                "unexpected network destination");
        Ok(response)
    }).await
}

async fn read<F: Future<Output = Result<Response>>>(
    request: Arguments,
    mut get: impl FnMut(Url) -> F,
) -> Result<Page> {
    let mut url = destination::parse(&request.url, None)?;
    for hop in 0..=MAX_REDIRECTS {
        let mut response = get(url.clone()).await?;
        if matches!(
            response.status(),
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            ensure!(hop < MAX_REDIRECTS, "too many redirects");
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| anyhow!("redirect has no valid destination"))?;
            url = destination::parse(location, Some(&url))?;
            continue;
        }
        ensure!(
            response.status().is_success(),
            "HTTP status {}",
            response.status().as_u16()
        );
        let mime = media_type(&response)?;
        let length = response.content_length();
        ensure!(
            length.is_none_or(|size| size <= MAX_BYTES as u64),
            "document exceeds 2 MiB"
        );
        let length_hint = length.unwrap_or(MAX_BYTES as u64) as usize;
        let mut data = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow!("incomplete response body"))?
        {
            append_chunk(&mut data, &chunk, length_hint)?;
        }
        // Conversion is CPU work. Keep the deadline and cancellation future
        // pollable while parsing a bounded, untrusted document.
        return blocking_render(move || Page::render(url, mime, data, &request)).await;
    }
    bail!("too many redirects")
}

// A dropped wait must not pin a downloaded body behind other blocking
// tasks. Once a parser takes the closure, its bounded work is left alone.
struct QueuedRender<F>(Arc<Mutex<Option<F>>>);

impl<F> Drop for QueuedRender<F> {
    fn drop(&mut self) {
        let pending = self
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        drop(pending);
    }
}

async fn blocking_render(render: impl FnOnce() -> Result<Page> + Send + 'static) -> Result<Page> {
    let input = Arc::new(Mutex::new(Some(render)));
    let _queued = QueuedRender(Arc::clone(&input));
    tokio::task::spawn_blocking(move || {
        let render = input
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        render.ok_or_else(|| anyhow!("document conversion canceled"))?()
    })
    .await
    .map_err(|_| anyhow!("document conversion failed"))?
}

fn append_chunk(data: &mut Vec<u8>, chunk: &[u8], length_hint: usize) -> Result<()> {
    ensure!(
        chunk.len() <= MAX_BYTES - data.len(),
        "document exceeds 2 MiB"
    );
    let needed = data.len() + chunk.len();
    if needed > data.capacity() {
        // Keep geometric growth, but do not double past a known final
        // size. Never reserve solely because a response advertised a length.
        // A contradicted hint cannot turn reads into per-chunk reallocations.
        let ceiling = if needed <= length_hint {
            length_hint
        } else {
            MAX_BYTES
        };
        let capacity = data
            .capacity()
            .saturating_mul(2)
            .max(8)
            .min(ceiling)
            .max(needed);
        data.reserve_exact(capacity - data.len());
    }
    data.extend_from_slice(chunk);
    Ok(())
}

fn media_type(response: &Response) -> Result<String> {
    ensure!(
        response
            .headers()
            .get_all(CONTENT_ENCODING)
            .iter()
            .all(|value| value.as_bytes().eq_ignore_ascii_case(b"identity")),
        "encoded response rejected"
    );
    let mut content_types = response.headers().get_all(CONTENT_TYPE).iter();
    let header = content_types
        .next()
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| anyhow!("missing document content type"))?;
    ensure!(
        content_types.next().is_none(),
        "ambiguous response content type"
    );
    let mut fields = header.split(';');
    let mime = fields
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    ensure!(
        matches!(
            mime.as_str(),
            "text/html"
                | "text/plain"
                | "text/markdown"
                | "text/x-markdown"
                | "text/xml"
                | "text/csv"
                | "text/css"
                | "text/yaml"
                | "application/json"
                | "application/xml"
                | "application/xhtml+xml"
                | "application/yaml"
        ) || (mime.starts_with("application/") && mime.ends_with("+json") && mime.len() <= 128),
        "expected a text document, HTML, JSON or XML"
    );
    for field in fields {
        if let Some((key, value)) = field.split_once('=')
            && key.trim().eq_ignore_ascii_case("charset")
        {
            ensure!(
                matches!(
                    value.trim().trim_matches('"').to_ascii_lowercase().as_str(),
                    "utf-8" | "utf8" | "us-ascii"
                ),
                "expected a UTF-8 document"
            );
        }
    }
    Ok(mime)
}

#[cfg(test)]
mod tests;
