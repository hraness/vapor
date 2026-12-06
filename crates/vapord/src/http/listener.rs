use axum::serve::Listener;
use futures_util::future::Either;
use std::io;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, UnixListener};

/// Only the accepted transport varies. Both listeners keep Axum's native retry
/// policy and retain the actual peer and bound addresses.
pub(super) enum ApiListener {
    Tcp(TcpListener),
    Unix(UnixListener),
}

pub(super) trait ApiStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> ApiStream for T {}

impl Listener for ApiListener {
    type Io = Box<dyn ApiStream>;
    type Addr = Either<std::net::SocketAddr, tokio::net::unix::SocketAddr>;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self {
            Self::Tcp(listener) => {
                let (stream, address) = Listener::accept(listener).await;
                (Box::new(stream), Either::Left(address))
            }
            Self::Unix(listener) => {
                let (stream, address) = Listener::accept(listener).await;
                (Box::new(stream), Either::Right(address))
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        match self {
            Self::Tcp(listener) => listener.local_addr().map(Either::Left),
            Self::Unix(listener) => listener.local_addr().map(Either::Right),
        }
    }
}
