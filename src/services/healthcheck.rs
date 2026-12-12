//! `ryokan --healthcheck`: the container's own health probe.
//!
//! The image used to carry `curl` for one job, `curl -fsS
//! http://localhost:8978/login`. This asks the same question with
//! nothing but the standard library: is a Ryokan answering on the
//! address it was told to listen on? It runs before the runtime's
//! logging and touches no state, so Docker can call it every 30 seconds
//! as any user.
//!
//! "Up" is curl's `-f`: any status below 400. A container with no
//! account yet answers `/login` with a 303 to `/setup`, which is a
//! running Ryokan.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

/// How long the probe waits to connect, and again for the first line
/// of the answer. Docker's own limit on the command is 5 seconds.
pub const TIMEOUT: Duration = Duration::from_secs(3);

/// The addresses to probe, in order, for a server bound to
/// `listen_addr` (`LISTEN_ADDR`: `0.0.0.0:8978`, `[::]:8978`,
/// `192.168.1.5:9000`, `localhost:8978`). A wildcard bind is reached
/// over loopback. A `[::]` one also takes IPv4, which is the only way
/// in where the container's network has IPv6 turned off (a common
/// setting beside a VPN container): there `::1` does not exist while
/// the listener serves, so `127.0.0.1` is tried after it.
pub fn targets(listen_addr: &str) -> Result<Vec<SocketAddr>, String> {
    let addr = listen_addr
        .to_socket_addrs()
        .map_err(|e| format!("LISTEN_ADDR {listen_addr:?} is not an address: {e}"))?
        .next()
        .ok_or_else(|| format!("LISTEN_ADDR {listen_addr:?} names no address"))?;
    if !addr.ip().is_unspecified() {
        return Ok(vec![addr]);
    }
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, addr.port()));
    Ok(match addr.ip() {
        IpAddr::V4(_) => vec![v4],
        IpAddr::V6(_) => vec![SocketAddr::from((Ipv6Addr::LOCALHOST, addr.port())), v4],
    })
}

/// Request `/login` from `addr` and judge the status line.
pub fn probe(addr: SocketAddr, timeout: Duration) -> Result<(), String> {
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("no connection to {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
        .map_err(|e| format!("{addr}: {e}"))?;
    // The Host is the address itself: an IP literal always passes the
    // host check (`handlers::host_check`), whatever names are allowed.
    // Built first and sent in one write: `write!` straight to the socket
    // sends each piece of the format on its own, and a server that
    // answers and closes after the first piece resets the rest.
    let request = format!(
        "GET /login HTTP/1.1\r\nHost: {addr}\r\nUser-Agent: Ryokan/0.1 healthcheck\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("{addr} took no request: {e}"))?;
    let mut line = String::new();
    BufReader::new(stream.take(256))
        .read_line(&mut line)
        .map_err(|e| format!("{addr} gave no answer: {e}"))?;
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .filter(|_| line.starts_with("HTTP/"))
        .ok_or_else(|| format!("{addr} did not answer like a web server"))?;
    if status < 400 {
        Ok(())
    } else {
        Err(format!("{addr} answered /login with {status}"))
    }
}

/// The whole check for the `--healthcheck` mode: healthy when any of
/// the addresses answers, and otherwise the first one's reason.
pub fn run(listen_addr: &str) -> Result<(), String> {
    let mut reason = None;
    for addr in targets(listen_addr)? {
        match probe(addr, TIMEOUT) {
            Ok(()) => return Ok(()),
            Err(e) => {
                reason.get_or_insert(e);
            }
        }
    }
    Err(reason.unwrap_or_else(|| format!("LISTEN_ADDR {listen_addr:?} names no address")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// A one-shot server on a free loopback port that answers its first
    /// connection with `answer` (or holds it open, saying nothing, when
    /// `answer` is `None`).
    fn server(answer: Option<&'static str>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                // Read the whole request before answering. Closing with
                // part of it unread resets the connection, and the probe
                // then fails on its own write or read (the test failed
                // that way under load).
                let mut request = Vec::new();
                let mut chunk = [0u8; 512];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(n) if n > 0 => request.extend_from_slice(&chunk[..n]),
                        _ => break,
                    }
                }
                match answer {
                    Some(answer) => {
                        let _ = stream.write_all(answer.as_bytes());
                    }
                    None => std::thread::sleep(Duration::from_secs(2)),
                }
            }
        });
        addr
    }

    #[test]
    fn a_wildcard_bind_is_probed_over_loopback() {
        let one = |s: &str| vec![s.parse::<SocketAddr>().unwrap()];
        assert_eq!(targets("0.0.0.0:8978").unwrap(), one("127.0.0.1:8978"));
        assert_eq!(
            targets("[::]:9000").unwrap(),
            vec![
                "[::1]:9000".parse::<SocketAddr>().unwrap(),
                "127.0.0.1:9000".parse().unwrap()
            ]
        );
        // A bind to one address is probed there.
        assert_eq!(targets("192.0.2.7:8978").unwrap(), one("192.0.2.7:8978"));
        assert!(targets("not an address").is_err());
    }

    #[test]
    fn a_dual_stack_bind_is_healthy_when_only_ipv4_loopback_answers() {
        // Nothing answers on `::1` (as where IPv6 is turned off), and
        // the IPv4 side of the same port does.
        let addr = server(Some("HTTP/1.1 200 OK\r\n\r\n"));
        assert_eq!(run(&format!("[::]:{}", addr.port())), Ok(()));
        // With neither side answering, the reason is the first one's.
        let free = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let err = run(&format!("[::]:{}", free.port())).unwrap_err();
        assert!(err.starts_with("no connection to [::1]:"), "{err}");
    }

    #[test]
    fn a_page_or_a_redirect_is_up_and_an_error_is_not() {
        let quick = Duration::from_millis(500);
        assert_eq!(
            probe(server(Some("HTTP/1.1 200 OK\r\n\r\n")), quick),
            Ok(())
        );
        // A fresh install sends /login to /setup.
        assert_eq!(
            probe(
                server(Some("HTTP/1.1 303 See Other\r\nLocation: /setup\r\n\r\n")),
                quick
            ),
            Ok(())
        );
        let err = probe(
            server(Some("HTTP/1.1 503 Service Unavailable\r\n\r\n")),
            quick,
        )
        .unwrap_err();
        assert!(err.ends_with("answered /login with 503"), "{err}");
        // The host check's answer for a name it doesn't know.
        assert!(
            probe(
                server(Some("HTTP/1.1 421 Misdirected Request\r\n\r\n")),
                quick
            )
            .is_err()
        );
    }

    #[test]
    fn nothing_listening_something_else_and_silence_are_all_down() {
        let quick = Duration::from_millis(300);
        // A port nothing listens on: bind one, then let it go.
        let free = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let err = probe(free, quick).unwrap_err();
        assert!(err.starts_with("no connection to "), "{err}");
        // Something that is not a web server.
        let err = probe(server(Some("SSH-2.0-OpenSSH_9.9\r\n")), quick).unwrap_err();
        assert!(err.ends_with("did not answer like a web server"), "{err}");
        // A server that takes the connection and never answers is given
        // up on at the limit, not waited for.
        let started = std::time::Instant::now();
        assert!(probe(server(None), quick).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
