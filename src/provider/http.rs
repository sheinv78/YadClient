use crate::{Result, provider::ReadStream};
use reqwest::{StatusCode, blocking::Response, header::CONTENT_RANGE};
use std::io::{self, Read};

pub(crate) fn validate_range(
    response: Response,
    size: i64,
    start: i64,
    end: i64,
) -> Result<ReadStream> {
    match response.status() {
        StatusCode::PARTIAL_CONTENT => {
            let expected = format!("{start}-{}/{size}", end - 1);
            if response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                // Mail возвращает bytes= вместо стандартного bytes с пробелом.
                .and_then(|v| {
                    v.strip_prefix("bytes ")
                        .or_else(|| v.strip_prefix("bytes="))
                })
                != Some(&expected)
            {
                return Err("Download server returned a different byte range".into());
            }
            Ok(Box::new(response))
        }
        StatusCode::OK => {
            let mut response = response;
            if response.content_length().is_some_and(|n| n != size as u64) {
                return Err("Download size differs from the placeholder".into());
            }
            if start > 0
                && io::copy(&mut (&mut response).take(start as u64), &mut io::sink())?
                    != start as u64
            {
                return Err("Download ended before the requested offset".into());
            }
            Ok(Box::new(response))
        }
        status => Err(format!("Download server returned HTTP {status}").into()),
    }
}
