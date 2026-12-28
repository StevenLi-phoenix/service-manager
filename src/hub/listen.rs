//! Listeners of the hub. An address that cannot be bound yet (typically the tailnet IP, when the hub starts before
//! tailscaled) is retried with backoff until it can be; the other listeners serve meanwhile. A bound listener needs no
//! further care: the kernel keeps a listening socket when its address goes away and serves it again when it returns.

use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use tokio::net::TcpListener;

use crate::log;
use crate::util::{ERROR, INFO, WARN};

/// Backoff between bind attempts, and how often an unchanged failure is logged again.
#[derive(Clone, Copy)]
pub struct Retry {
    pub first: Duration,
    pub max: Duration,
    pub log_every: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Retry { first: Duration::from_secs(1), max: Duration::from_secs(10), log_every: Duration::from_secs(600) }
    }
}

/// Binds every address once and serves `app` on each; the ones that fail keep being retried in their own task. Returns
/// how many are bound now: with 0 the caller gives up, and the tasks end with its runtime.
pub async fn start(addrs: &[SocketAddr], app: axum::Router, retry: Retry) -> usize {
    let mut bound = 0;
    for &addr in addrs {
        let app = app.clone();
        match TcpListener::bind(addr).await {
            Ok(l) => {
                log!(INFO, "hub", "listening on {}", local(&l, addr));
                bound += 1;
                tokio::spawn(serve(l, addr, app));
            }
            Err(e) => {
                tokio::spawn(async move {
                    let l = bind_retry(addr, e, retry).await;
                    serve(l, addr, app).await;
                });
            }
        }
    }
    bound
}

/// Retries until `addr` is bound. Logs the first failure, a different error, and the same one every `log_every`.
async fn bind_retry(addr: SocketAddr, first_err: io::Error, retry: Retry) -> TcpListener {
    let level = if addr.ip().is_loopback() { ERROR } else { WARN };
    let t0 = Instant::now();
    let mut last = first_err.to_string();
    let mut logged = t0;
    let mut wait = retry.first;
    log!(level, "hub", "bind {addr}: {last}; retrying");
    loop {
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(retry.max);
        match TcpListener::bind(addr).await {
            Ok(l) => {
                log!(INFO, "hub", "listening on {} (after {} s of retries)", local(&l, addr), t0.elapsed().as_secs());
                return l;
            }
            Err(e) => {
                let e = e.to_string();
                if e != last || logged.elapsed() >= retry.log_every {
                    log!(level, "hub", "bind {addr}: {e}; still retrying after {} s", t0.elapsed().as_secs());
                    last = e;
                    logged = Instant::now();
                }
            }
        }
    }
}

async fn serve(l: TcpListener, addr: SocketAddr, app: axum::Router) {
    let local = local(&l, addr);
    if let Err(e) = axum::serve(l, app).await {
        log!(ERROR, "hub", "server on {local}: {e}");
    }
}

fn local(l: &TcpListener, addr: SocketAddr) -> SocketAddr {
    l.local_addr().unwrap_or(addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAST: Retry = Retry { first: Duration::from_millis(10), max: Duration::from_millis(40), log_every: Duration::from_secs(600) };

    /// A loopback address held by the returned listener: binding it fails until the listener is dropped.
    fn taken() -> (std::net::TcpListener, SocketAddr) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        (l, addr)
    }

    async fn connects(addr: SocketAddr, within: Duration) -> bool {
        let t0 = Instant::now();
        while t0.elapsed() < within {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    #[tokio::test]
    async fn retries_until_the_address_is_available() {
        let (held, addr) = taken();
        let err = TcpListener::bind(addr).await.unwrap_err();
        let task = tokio::spawn(bind_retry(addr, err, FAST));
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!task.is_finished());
        drop(held);
        let l = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        assert_eq!(l.local_addr().unwrap(), addr);
    }

    #[tokio::test]
    async fn one_failing_address_does_not_stop_the_others() {
        let (held, late) = taken();
        let (free, ok) = taken();
        drop(free);
        assert_eq!(start(&[late, ok], axum::Router::new(), FAST).await, 1);
        assert!(connects(ok, Duration::from_secs(5)).await);
        drop(held);
        assert!(connects(late, Duration::from_secs(5)).await);
    }

    #[tokio::test]
    async fn reports_when_nothing_could_be_bound() {
        let (_held, addr) = taken();
        assert_eq!(start(&[addr], axum::Router::new(), FAST).await, 0);
    }
}
