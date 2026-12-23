//! Bounded length-prefixed JSON framing, shared with Unix transport tests.
use crate::{
    HelperError, Result,
    protocol::{MAX_FRAME_BYTES, WireError},
};
use serde_json::Value;
#[cfg(any(target_os = "linux", windows, test))]
use {
    serde::Serialize,
    std::time::Duration,
    tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
};

/// Encodes a reply. One that is too large becomes an error the client can show, instead of
/// a connection that closes without a word.
pub(super) fn encode_response(result: Result<Value>) -> Result<Vec<u8>> {
    let encode = |result: Result<Value>| {
        serde_json::to_vec(&result.map_err(WireError::from))
            .map_err(|e| HelperError::Protocol(e.to_string()))
    };
    let bytes = encode(result)?;
    if bytes.len() <= MAX_FRAME_BYTES {
        return Ok(bytes);
    }
    encode(Err(HelperError::Protocol(
        "Helper response exceeds 1 MiB".into(),
    )))
}
#[cfg(any(target_os = "linux", windows, test))]
pub(super) async fn read_body<R: AsyncRead + Unpin>(
    reader: &mut R,
    length: usize,
    deadline: Duration,
) -> Result<Vec<u8>> {
    if length == 0 || length > MAX_FRAME_BYTES {
        return Err(HelperError::Protocol(
            "Frame length must be 1 byte through 1 MiB".into(),
        ));
    }
    let mut bytes = vec![0; length];
    tokio::time::timeout(deadline, reader.read_exact(&mut bytes))
        .await
        .map_err(|_| HelperError::Protocol("Frame body timed out".into()))?
        .map_err(|e| HelperError::transport("read frame body", e))?;
    Ok(bytes)
}
#[cfg(any(target_os = "linux", windows))]
pub(super) async fn write_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    result: Result<Value>,
    deadline: Duration,
) -> Result<()> {
    write_bytes(writer, &encode_response(result)?, deadline).await
}
#[cfg(any(target_os = "linux", windows, test))]
pub(super) async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
    deadline: Duration,
) -> Result<()> {
    let bytes = serde_json::to_vec(value).map_err(|e| HelperError::Protocol(e.to_string()))?;
    write_bytes(writer, &bytes, deadline).await
}
#[cfg(any(target_os = "linux", windows, test))]
async fn write_bytes<W: AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
    deadline: Duration,
) -> Result<()> {
    if bytes.is_empty() || bytes.len() > MAX_FRAME_BYTES {
        return Err(HelperError::Protocol("Message exceeds 1 MiB".into()));
    }
    tokio::time::timeout(deadline, async {
        writer.write_u32(bytes.len() as u32).await?;
        writer.write_all(bytes).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| HelperError::Protocol("Frame write timed out".into()))?
    .map_err(|e| HelperError::transport("write frame", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    const DEADLINE: Duration = Duration::from_millis(20);

    #[test]
    fn an_oversized_response_becomes_a_readable_error() {
        let decode = |bytes: Vec<u8>| -> std::result::Result<Value, WireError> {
            serde_json::from_slice(&bytes).unwrap()
        };
        let small = encode_response(Ok(Value::from("ok"))).unwrap();
        assert_eq!(decode(small).unwrap(), "ok");
        let large = encode_response(Ok(Value::from("x".repeat(MAX_FRAME_BYTES)))).unwrap();
        assert!(matches!(decode(large), Err(WireError::Protocol(_))));
    }

    #[tokio::test]
    async fn validates_lengths_before_reading_or_allocating() {
        let (_writer, mut reader) = tokio::io::duplex(8);
        for size in [0, MAX_FRAME_BYTES + 1, usize::MAX] {
            assert!(matches!(
                read_body(&mut reader, size, DEADLINE).await,
                Err(HelperError::Protocol(_))
            ));
        }
    }
    #[tokio::test]
    async fn truncated_and_stalled_frames_fail() {
        let (mut writer, mut reader) = tokio::io::duplex(8);
        writer.write_all(b"abc").await.unwrap();
        drop(writer);
        assert!(read_body(&mut reader, 4, DEADLINE).await.is_err());
        let (_writer, mut reader) = tokio::io::duplex(8);
        assert!(matches!(
            read_body(&mut reader, 1, DEADLINE).await,
            Err(HelperError::Protocol(_))
        ));
    }
    #[tokio::test]
    async fn framing_round_trip_preserves_payload() {
        let (mut writer, mut reader) = tokio::io::duplex(128);
        let value = serde_json::json!({"kind":"status"});
        write_frame(&mut writer, &value, DEADLINE).await.unwrap();
        let size = reader.read_u32().await.unwrap() as usize;
        let decoded: serde_json::Value =
            serde_json::from_slice(&read_body(&mut reader, size, DEADLINE).await.unwrap()).unwrap();
        assert_eq!(value, decoded);
    }
    #[tokio::test]
    async fn broken_and_backpressured_writers_fail_within_deadline() {
        let (mut writer, reader) = tokio::io::duplex(1);
        drop(reader);
        assert!(write_frame(&mut writer, &true, DEADLINE).await.is_err());
        let (mut writer, _reader) = tokio::io::duplex(1);
        assert!(matches!(
            write_frame(&mut writer, &true, DEADLINE).await,
            Err(HelperError::Protocol(_))
        ));
    }
}
