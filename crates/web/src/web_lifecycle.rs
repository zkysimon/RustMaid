//! A configured console can release its socket while admitted HTTP requests drain.
use std::{future::pending, io, net::SocketAddr};

use axum::{serve::Listener, Router};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinSet,
};

use crate::{serve_on, WebError};

#[cfg(test)]
mod tests;

// Fields drop in declaration order. The receiver sees closure only after the
// socket has been released, independently of when the last HTTP request ends.
struct Socket {
    listener: TcpListener,
    _released: oneshot::Sender<()>,
}

impl Listener for Socket {
    type Addr = SocketAddr;
    type Io = TcpStream;

    async fn accept(&mut self) -> (TcpStream, SocketAddr) {
        Listener::accept(&mut self.listener).await
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

struct Accepting {
    stop: Option<oneshot::Sender<()>>,
    released: oneshot::Receiver<()>,
}

/// The supervisor serializes changes to one address and one protected router.
pub struct ConsoleListener {
    address: SocketAddr,
    routes: Router,
    accepting: Option<Accepting>,
    servers: JoinSet<Result<(), WebError>>,
}

impl ConsoleListener {
    pub fn new(listener: TcpListener, routes: Router) -> io::Result<Self> {
        let mut console = Self {
            address: listener.local_addr()?,
            routes,
            accepting: None,
            servers: JoinSet::new(),
        };
        console.accept_on(listener);
        Ok(console)
    }

    fn accept_on(&mut self, listener: TcpListener) {
        let (stop, stopping) = oneshot::channel();
        let (closed, released) = oneshot::channel();
        let socket = Socket {
            listener,
            _released: closed,
        };
        self.servers
            .spawn(serve_on(socket, self.routes.clone(), async move {
                let _ = stopping.await;
            }));
        self.accepting = Some(Accepting {
            stop: Some(stop),
            released,
        });
    }

    pub async fn start(&mut self) -> io::Result<()> {
        if self
            .accepting
            .as_ref()
            .is_some_and(|socket| socket.stop.is_none())
        {
            // A cancelled stop may already have signalled this socket.
            self.stop().await;
        }
        if self.accepting.is_none() {
            // Pin the resolved address and actual port, including WEB_PORT=0.
            self.accept_on(TcpListener::bind(self.address).await?);
        }
        Ok(())
    }

    pub async fn stop(&mut self) {
        if let Some(accepting) = self.accepting.as_mut() {
            drop(accepting.stop.take());
            let _ = (&mut accepting.released).await;
            self.accepting = None;
        }
    }

    /// Observe server errors while serving and reap retired sessions while idle.
    pub async fn finished(&mut self) -> Result<(), WebError> {
        match self.servers.join_next().await {
            Some(done) => done.map_err(io::Error::other)?,
            None => pending().await,
        }
    }

    pub async fn shutdown(mut self) -> Result<(), WebError> {
        self.stop().await;
        while !self.servers.is_empty() {
            self.finished().await?;
        }
        Ok(())
    }
}
