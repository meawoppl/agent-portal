use super::*;
use axum::{body::Bytes, http::HeaderMap};
use hmac::{Hmac, Mac};

const BAD: AppError = AppError::BadRequest("Invalid Pebble webhook fields");
pub(super) const MAX_TEXT: usize = 64 * 1024;

pub(super) struct SignedEvent {
    pub delivery: String,
    pub test: bool,
    trigger: String,
    timestamp: String,
    signature: [u8; 32],
}

fn required<'a>(headers: &'a HeaderMap, name: &'static str) -> Result<&'a str, AppError> {
    let mut values = headers.get_all(name).iter();
    let value = values.next().and_then(|v| v.to_str().ok()).ok_or(BAD)?;
    if values.next().is_some() {
        return Err(BAD);
    }
    Ok(value)
}

impl SignedEvent {
    pub fn headers(headers: &HeaderMap, now: i64) -> Result<Self, AppError> {
        if required(headers, "x-index-webhook-version")? != "1" {
            return Err(AppError::BadRequest("Unsupported Pebble webhook version"));
        }
        let trigger = required(headers, "x-index-trigger")?;
        let test = match headers.contains_key("x-index-test") {
            true => match required(headers, "x-index-test")? {
                "true" => true,
                "false" => false,
                _ => return Err(BAD),
            },
            false => false,
        };
        if !matches!(
            (trigger, test),
            ("test-event", true) | ("single-click-hold" | "double-click-hold", false)
        ) {
            return Err(BAD);
        }
        let timestamp = required(headers, "x-index-timestamp")?;
        let issued = timestamp
            .parse::<i64>()
            .map_err(|_| AppError::Unauthorized)?;
        if issued.abs_diff(now) > 300 {
            return Err(AppError::Unauthorized);
        }
        let delivery = required(headers, "x-index-delivery")?;
        if delivery.is_empty()
            || delivery.len() > 128
            || !delivery.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(BAD);
        }
        let mut signature = [0; 32];
        hex::decode_to_slice(required(headers, "x-index-signature")?, &mut signature)
            .map_err(|_| AppError::Unauthorized)?;
        Ok(Self {
            delivery: delivery.to_owned(),
            test,
            trigger: trigger.to_owned(),
            timestamp: timestamp.to_owned(),
            signature,
        })
    }

    pub fn verify(&self, secret: &str, body: &[u8]) -> Result<(), AppError> {
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes())
            .map_err(|_| AppError::Unauthorized)?;
        let prefix = format!(
            "v1\n{}\n{}\n{}\n{}\n",
            self.timestamp,
            self.delivery,
            self.trigger,
            u8::from(self.test)
        );
        mac.update(prefix.as_bytes());
        mac.update(body);
        mac.verify_slice(&self.signature)
            .map_err(|_| AppError::Unauthorized)
    }
}

pub(super) struct Recording {
    pub audio: Option<Bytes>,
    pub transcript: Option<String>,
    pub recorded_at: i64,
}

pub(super) async fn parse(
    body: Bytes,
    content_type: &str,
    is_test: bool,
    max_audio: usize,
) -> Result<Recording, AppError> {
    let boundary = multer::parse_boundary(content_type).map_err(|_| BAD)?;
    let mut parts = multer::Multipart::new(
        futures_util::stream::once(async move { Ok::<_, std::io::Error>(body) }),
        boundary,
    );
    let mut audio = None;
    let mut transcript = None;
    let mut client = None;
    let mut recorded_at = None;
    let mut test = None;
    while let Some(field) = parts.next_field().await.map_err(|_| BAD)? {
        match field.name().unwrap_or_default() {
            "audio" if audio.is_none() => {
                if !field
                    .content_type()
                    .is_some_and(|m| m.essence_str().eq_ignore_ascii_case("audio/mp4"))
                {
                    return Err(BAD);
                }
                let bytes = field.bytes().await.map_err(|_| BAD)?;
                if bytes.len() > max_audio {
                    return Err(AppError::PayloadTooLarge(
                        "Recording exceeds the Portal audio limit".into(),
                    ));
                }
                if bytes.is_empty() {
                    return Err(BAD);
                }
                audio = Some(bytes);
            }
            "transcription" if transcript.is_none() => {
                let bytes = field.bytes().await.map_err(|_| BAD)?;
                if bytes.len() > MAX_TEXT {
                    return Err(AppError::PayloadTooLarge(
                        "Transcript exceeds 64 KiB".into(),
                    ));
                }
                transcript = Some(
                    std::str::from_utf8(&bytes)
                        .map_err(|_| BAD)?
                        .trim()
                        .to_owned(),
                );
            }
            "client" if client.is_none() => client = Some(field.text().await.map_err(|_| BAD)?),
            "recordedAt" if recorded_at.is_none() => {
                recorded_at = Some(
                    field
                        .text()
                        .await
                        .map_err(|_| BAD)?
                        .parse::<i64>()
                        .map_err(|_| BAD)?,
                )
            }
            "test" if test.is_none() => test = Some(field.text().await.map_err(|_| BAD)?),
            "audio" | "transcription" | "client" | "recordedAt" | "test" => return Err(BAD),
            _ => {} // Optional location and future fields are deliberately discarded.
        }
    }
    if client.as_deref() != Some("ring")
        || (is_test && (test.as_deref() != Some("true") || audio.is_some()))
        || (!is_test && test.is_some())
    {
        return Err(BAD);
    }
    let transcript = transcript.filter(|s| !s.is_empty());
    if transcript.is_none() && audio.is_none() {
        return Err(AppError::BadRequest("Empty Pebble recording"));
    }
    Ok(Recording {
        audio,
        transcript,
        recorded_at: recorded_at.ok_or(BAD)?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    #[tokio::test]
    async fn multipart_rejects_duplicate_fields_and_mislabeled_test_events() {
        let common = "--ring\r\nContent-Disposition: form-data; name=\"client\"\r\n\r\nring\r\n--ring\r\nContent-Disposition: form-data; name=\"recordedAt\"\r\n\r\n1234567890\r\n";
        let words =
            "--ring\r\nContent-Disposition: form-data; name=\"transcription\"\r\n\r\nhello\r\n";
        let test = "--ring\r\nContent-Disposition: form-data; name=\"test\"\r\n\r\ntrue\r\n";
        let mime = "multipart/form-data; boundary=ring";
        let payload = |parts: &str| Bytes::from(format!("{common}{parts}--ring--\r\n"));
        let live = parse(payload(words), mime, false, 1024).await.unwrap();
        assert_eq!(live.transcript.as_deref(), Some("hello"));
        assert_eq!(live.recorded_at, 1234567890);
        assert!(
            parse(payload(&format!("{words}{words}")), mime, false, 1024)
                .await
                .is_err()
        );
        assert!(parse(payload(words), mime, true, 1024).await.is_err());
        assert!(parse(payload(&format!("{words}{test}")), mime, false, 1024)
            .await
            .is_err());
        assert!(parse(payload(&format!("{words}{test}")), mime, true, 1024)
            .await
            .is_ok());
    }

    #[test]
    fn signature_covers_delivery_gesture_test_flag_and_raw_bytes() {
        let body = b"--b\r\nraw\x00\xff\r\n--b--\r\n";
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(b"test-key").unwrap();
        mac.update(b"v1\n105\ndelivery1\nsingle-click-hold\n0\n");
        mac.update(body);
        let mut headers = HeaderMap::new();
        for (k, v) in [
            ("x-index-webhook-version", "1"),
            ("x-index-timestamp", "105"),
            ("x-index-trigger", "single-click-hold"),
            ("x-index-delivery", "delivery1"),
        ] {
            headers.insert(k, HeaderValue::from_static(v));
        }
        headers.insert(
            "x-index-signature",
            HeaderValue::from_str(&hex::encode(mac.finalize().into_bytes())).unwrap(),
        );
        let event = SignedEvent::headers(&headers, 405).unwrap();
        assert!(event.verify("test-key", body).is_ok());
        assert!(event.verify("test-key", b"altered").is_err());
        assert!(event.verify("rotated", body).is_err());
        assert!(SignedEvent::headers(&headers, 406).is_err());
        headers.insert("x-index-delivery", HeaderValue::from_static("different"));
        assert!(SignedEvent::headers(&headers, 105)
            .unwrap()
            .verify("test-key", body)
            .is_err());
        headers.insert("x-index-test", HeaderValue::from_static("true"));
        assert!(SignedEvent::headers(&headers, 105).is_err());
    }
}
