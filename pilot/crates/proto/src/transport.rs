use tokio::io::{AsyncRead, AsyncWrite};

/// The object-safe byte stream implemented by every transport (stdio, SSH
/// child pipes, Noise over TCP). The protocol layer only sees this trait.
pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

pub type BoxStream = Box<dyn AsyncStream>;

/// Erase a concrete stream type.
pub fn boxed<S>(stream: S) -> BoxStream
where
    S: AsyncStream + 'static,
{
    Box::new(stream)
}
