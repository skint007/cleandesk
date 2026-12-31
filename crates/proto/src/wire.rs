use anyhow::{Context, Result, bail};
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Largest message accepted where the peer sends only control traffic.
pub const CONTROL_LIMIT: usize = 64 * 1024;
/// Largest message accepted from a viewer in a session. Its largest is copied text.
pub const SESSION_LIMIT: usize = crate::CLIPBOARD_LIMIT + 1024;
/// Largest message accepted on a connection for sound. Its largest is a reason why there is none.
pub const SOUND_LIMIT: usize = 4 * 1024;
/// Largest message accepted where the peer sends video or a whole directory.
pub const VIDEO_LIMIT: usize = 16 * 1024 * 1024;

pub async fn write_msg<T: Serialize>(w: &mut (impl AsyncWrite + Unpin), msg: &T) -> Result<()> {
    let mut buf = postcard::to_extend(msg, vec![0u8; 4]).context("encoding message")?;
    let len = u32::try_from(buf.len() - 4).context("message too large")?;
    buf[..4].copy_from_slice(&len.to_le_bytes());
    w.write_all(&buf).await?;
    w.flush().await?;
    Ok(())
}

/// Not cancel safe: dropping the future part way through a message loses the stream position.
/// Give each connection a dedicated reader rather than calling this inside `select!`.
pub async fn read_msg<T: DeserializeOwned>(r: &mut (impl AsyncRead + Unpin), limit: usize) -> Result<T> {
    let len = r.read_u32_le().await.context("connection closed")? as usize;
    if len > limit {
        bail!("peer sent a {len} byte message, over the {limit} byte limit");
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await.context("connection closed")?;
    postcard::from_bytes(&buf).context("decoding message")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ViewerToAgent;

    #[tokio::test]
    async fn round_trip() {
        let mut buf = Vec::new();
        write_msg(&mut buf, &ViewerToAgent::Ack).await.unwrap();
        let msg: ViewerToAgent = read_msg(&mut buf.as_slice(), CONTROL_LIMIT).await.unwrap();
        assert!(matches!(msg, ViewerToAgent::Ack));
    }

    #[tokio::test]
    async fn oversized_message_is_refused_before_allocating() {
        let buf = u32::MAX.to_le_bytes();
        let err = read_msg::<ViewerToAgent>(&mut buf.as_slice(), CONTROL_LIMIT).await.unwrap_err();
        assert!(err.to_string().contains("limit"), "{err}");
    }
}
