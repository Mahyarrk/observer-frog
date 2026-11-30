//! A SOCKS5 bridge, because SimpleX and ordinary proxies disagree about authentication.
//!
//! **Why this exists, in one paragraph.** `simplex-chat` ships a SOCKS library that refuses to
//! connect unless the proxy negotiates *username/password* — a proxy offering only no-auth fails
//! with "cannot connect with no socks method of authentication", even though it is working fine for
//! every other client. Most proxies people actually run (Xray, several others) offer no-auth only.
//! So the bot cannot reach its relay through the proxy the operator configured. This module listens
//! on loopback, answers the handshake SimpleX insists on, and forwards to the operator's real proxy
//! using whichever method *that* proxy speaks. It is a translation layer for one library's quirk,
//! not a proxy of our own and not a way around authentication.
//!
//! It binds `127.0.0.1` only, starts only while a SimpleX route is ticked, and forwards only to the
//! endpoint in the config — it is not an open relay.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// Where the shim sends traffic, and how it must authenticate to get there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstream {
    pub addr: String,
    /// `Some((user, pass))` when the real proxy requires auth, `None` when it offers no-auth.
    pub credentials: Option<(String, String)>,
}

/// Split `user:pass@host:port` or `host:port` into an upstream.
///
/// The operator types one field either way; this decides which dialect to speak to their proxy.
pub fn parse_upstream(spec: &str) -> Result<Upstream, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("no proxy endpoint given".into());
    }
    let (creds, addr) = match spec.rsplit_once('@') {
        Some((auth, addr)) => {
            let (u, p) = auth
                .split_once(':')
                .ok_or_else(|| "proxy credentials must be user:pass".to_string())?;
            if u.is_empty() {
                return Err("proxy username is empty".into());
            }
            (Some((u.to_string(), p.to_string())), addr.to_string())
        }
        None => (None, spec.to_string()),
    };
    if !addr.contains(':') {
        return Err(format!("proxy endpoint must be host:port, got {addr:?}"));
    }
    Ok(Upstream { addr, credentials: creds })
}

const METHOD_NO_AUTH: u8 = 0x00;
const METHOD_USERPASS: u8 = 0x02;
const METHOD_NONE: u8 = 0xFF;

fn read_exact(s: &mut TcpStream, n: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf)?;
    Ok(buf)
}

/// Negotiate with the real proxy, using the method it actually supports.
fn connect_upstream(up: &Upstream) -> std::io::Result<TcpStream> {
    let mut s = TcpStream::connect(&up.addr)?;
    s.set_read_timeout(Some(Duration::from_secs(20)))?;

    let want = if up.credentials.is_some() { METHOD_USERPASS } else { METHOD_NO_AUTH };
    s.write_all(&[0x05, 0x01, want])?;
    let reply = read_exact(&mut s, 2)?;
    if reply[0] != 0x05 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "proxy is not SOCKS5",
        ));
    }
    if reply[1] != want {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            if want == METHOD_USERPASS {
                "proxy refused username/password auth".to_string()
            } else {
                "proxy refused no-auth".to_string()
            },
        ));
    }
    if let Some((u, p)) = &up.credentials {
        let mut msg = vec![0x01, u.len() as u8];
        msg.extend_from_slice(u.as_bytes());
        msg.push(p.len() as u8);
        msg.extend_from_slice(p.as_bytes());
        s.write_all(&msg)?;
        let ok = read_exact(&mut s, 2)?;
        if ok[1] != 0x00 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "proxy rejected the credentials",
            ));
        }
    }
    Ok(s)
}

/// Send CONNECT to the real proxy and check it agreed.
fn request_connect(s: &mut TcpStream, host: &str, port: u16) -> std::io::Result<()> {
    let mut msg = vec![0x05, 0x01, 0x00];
    match host.parse::<std::net::Ipv4Addr>() {
        Ok(ip) => {
            msg.push(0x01);
            msg.extend_from_slice(&ip.octets());
        }
        Err(_) => {
            let h = host.as_bytes();
            if h.len() > 255 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "hostname too long",
                ));
            }
            msg.push(0x03);
            msg.push(h.len() as u8);
            msg.extend_from_slice(h);
        }
    }
    msg.extend_from_slice(&port.to_be_bytes());
    s.write_all(&msg)?;

    let head = read_exact(s, 4)?;
    if head[0] != 0x05 || head[1] != 0x00 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            format!("proxy CONNECT failed with code {}", head[1]),
        ));
    }
    // Drain the bound address so the stream is positioned at the payload.
    match head[3] {
        0x01 => {
            read_exact(s, 6)?;
        }
        0x03 => {
            let n = read_exact(s, 1)?[0] as usize;
            read_exact(s, n + 2)?;
        }
        0x04 => {
            read_exact(s, 18)?;
        }
        _ => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "proxy sent an unknown address type",
            ))
        }
    }
    Ok(())
}

fn pipe(mut from: TcpStream, mut to: TcpStream) {
    let mut buf = [0u8; 16384];
    loop {
        match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if to.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
        }
    }
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}

fn handle_client(mut client: TcpStream, up: Upstream) {
    let _ = client.set_read_timeout(Some(Duration::from_secs(30)));

    // SimpleX insists on username/password. We accept whatever it offers: when the operator gave
    // credentials we cannot know whether SimpleX sends those or a generated isolation key, and the
    // only useful semantics here is "the real proxy decides" — our upstream hop carries the
    // operator's credentials, not SimpleX's.
    let greeting = match read_exact(&mut client, 2) {
        Ok(g) => g,
        Err(_) => return,
    };
    if greeting[0] != 0x05 {
        return;
    }
    let n = greeting[1] as usize;
    let methods = match read_exact(&mut client, n) {
        Ok(m) => m,
        Err(_) => return,
    };
    if !methods.contains(&METHOD_USERPASS) {
        // Nothing we can do for a client that will not do auth, and pretending otherwise would send
        // it into a proxy it cannot use.
        let _ = client.write_all(&[0x05, METHOD_NONE]);
        return;
    }
    if client.write_all(&[0x05, METHOD_USERPASS]).is_err() {
        return;
    }

    // Consume the credentials; they are not the operator's.
    let ver = match read_exact(&mut client, 2) {
        Ok(v) => v,
        Err(_) => return,
    };
    if ver[0] != 0x01 {
        let _ = client.write_all(&[0x01, 0x01]);
        return;
    }
    if read_exact(&mut client, ver[1] as usize).is_err() {
        let _ = client.write_all(&[0x01, 0x01]);
        return;
    }
    let plen = match read_exact(&mut client, 1) {
        Ok(p) => p[0] as usize,
        Err(_) => {
            let _ = client.write_all(&[0x01, 0x01]);
            return;
        }
    };
    if plen > 0 {
        if read_exact(&mut client, plen).is_err() {
            let _ = client.write_all(&[0x01, 0x01]);
            return;
        }
    }
    if client.write_all(&[0x01, 0x00]).is_err() {
        return;
    }

    // The CONNECT request.
    let req = match read_exact(&mut client, 4) {
        Ok(r) => r,
        Err(_) => return,
    };
    if req[1] != 0x01 {
        let _ = client.write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0]);
        return;
    }
    let host = match req[3] {
        0x01 => match read_exact(&mut client, 4) {
            Ok(b) => std::net::Ipv4Addr::new(b[0], b[1], b[2], b[3]).to_string(),
            Err(_) => return,
        },
        0x03 => {
            let l = match read_exact(&mut client, 1) {
                Ok(l) => l[0] as usize,
                Err(_) => return,
            };
            match read_exact(&mut client, l) {
                Ok(b) => match String::from_utf8(b) {
                    Ok(h) => h,
                    Err(_) => return,
                },
                Err(_) => return,
            }
        }
        _ => {
            let _ = client.write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0]);
            return;
        }
    };
    let port = match read_exact(&mut client, 2) {
        Ok(p) => u16::from_be_bytes([p[0], p[1]]),
        Err(_) => return,
    };

    let mut up_stream = match connect_upstream(&up) {
        Ok(s) => s,
        Err(_) => {
            let _ = client.write_all(&[0x05, 0x01, 0x00, 0x01, 0, 0, 0, 0, 0, 0]);
            return;
        }
    };
    if request_connect(&mut up_stream, &host, port).is_err() {
        let _ = client.write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0]);
        return;
    }
    let _ = up_stream.set_read_timeout(None);
    let _ = client.set_read_timeout(None);
    if client.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).is_err() {
        return;
    }

    let (c2, u2) = match (client.try_clone(), up_stream.try_clone()) {
        (Ok(c), Ok(u)) => (c, u),
        _ => return,
    };
    thread::spawn(move || pipe(u2, c2));
    pipe(client, up_stream);
}

/// Bind the shim and serve until `stop` is set. Returns the bound address.
///
/// Port 0 asks the OS for a free port; the caller passes whatever comes back to the bot.
pub fn serve(up: Upstream, port: u16, stop: Arc<AtomicBool>) -> std::io::Result<SocketAddr> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;

    thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((client, _)) => {
                    // A socket accepted from a non-blocking listener inherits the flag, so reads
                    // return EAGAIN instead of waiting. The handler must block.
                    let _ = client.set_nonblocking(false);
                    let up = up.clone();
                    thread::spawn(move || handle_client(client, up));
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(100));
                }
                Err(_) => thread::sleep(Duration::from_millis(250)),
            }
        }
    });
    Ok(addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_endpoint_without_credentials_means_no_auth_upstream() {
        let up = parse_upstream("127.0.0.1:1080").unwrap();
        assert_eq!(up.addr, "127.0.0.1:1080");
        assert_eq!(up.credentials, None);
    }

    #[test]
    fn credentials_are_split_off_the_endpoint() {
        let up = parse_upstream("observer:s3cret@127.0.0.1:20172").unwrap();
        assert_eq!(up.addr, "127.0.0.1:20172");
        assert_eq!(
            up.credentials,
            Some(("observer".to_string(), "s3cret".to_string()))
        );
    }

    #[test]
    fn a_password_may_contain_an_at_sign() {
        // The address is after the LAST '@', so a password with '@' still parses.
        let up = parse_upstream("u:p@ss@127.0.0.1:1080").unwrap();
        assert_eq!(up.addr, "127.0.0.1:1080");
        assert_eq!(up.credentials, Some(("u".to_string(), "p@ss".to_string())));
    }

    #[test]
    fn a_bad_endpoint_is_refused_rather_than_guessed() {
        assert!(parse_upstream("").is_err());
        assert!(parse_upstream("127.0.0.1").is_err());
        assert!(parse_upstream(":pass@127.0.0.1:1").is_err());
        assert!(parse_upstream("useronly@127.0.0.1:1").is_err());
    }

    /// The whole point: a client that only offers username/password gets through, and the upstream
    /// proxy that only speaks no-auth is reached anyway.
    #[test]
    fn a_password_only_client_reaches_a_no_auth_upstream() {
        use std::net::TcpListener;

        // Stand in for the operator's proxy: no-auth only, then a fixed body.
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_addr = upstream.local_addr().unwrap();
        thread::spawn(move || {
            if let Ok((mut s, _)) = upstream.accept() {
                let mut g = [0u8; 2];
                if s.read_exact(&mut g).is_err() {
                    return;
                }
                let mut m = vec![0u8; g[1] as usize];
                if s.read_exact(&mut m).is_err() {
                    return;
                }
                // It must have been offered no-auth.
                let _ = s.write_all(&[0x05, if m.contains(&0) { 0x00 } else { 0xFF }]);
                let mut r = [0u8; 4];
                if s.read_exact(&mut r).is_err() {
                    return;
                }
                // r[3] is ATYP; read the address in full, then the port.
                let addr_len = match r[3] {
                    0x01 => 4,
                    0x03 => {
                        let mut l = [0u8; 1];
                        if s.read_exact(&mut l).is_err() {
                            return;
                        }
                        l[0] as usize
                    }
                    0x04 => 16,
                    _ => return,
                };
                let mut rest = vec![0u8; addr_len + 2];
                if s.read_exact(&mut rest).is_err() {
                    return;
                }
                let _ = s.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0]);
                let _ = s.write_all(b"HELLO");
            }
        });

        let stop = Arc::new(AtomicBool::new(false));
        let up = parse_upstream(&up_addr.to_string()).unwrap();
        let addr = serve(up, 0, Arc::clone(&stop)).unwrap();

        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // Offer ONLY username/password, exactly as SimpleX does.
        c.write_all(&[0x05, 0x01, METHOD_USERPASS]).unwrap();
        let mut r = [0u8; 2];
        c.read_exact(&mut r).unwrap();
        assert_eq!(r, [0x05, METHOD_USERPASS], "shim must accept auth");

        c.write_all(&[0x01, 0x01, b'x', 0x01, b'y']).unwrap();
        c.read_exact(&mut r).unwrap();
        assert_eq!(r[1], 0x00, "credentials should be accepted");

        let host = b"example.test";
        let mut req = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
        req.extend_from_slice(host);
        req.extend_from_slice(&443u16.to_be_bytes());
        c.write_all(&req).unwrap();
        let mut head = [0u8; 10];
        c.read_exact(&mut head).unwrap();
        assert_eq!(head[1], 0x00, "CONNECT should succeed");

        let mut body = [0u8; 5];
        c.read_exact(&mut body).unwrap();
        assert_eq!(&body, b"HELLO");
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn a_client_that_cannot_do_auth_is_told_so() {
        let up = parse_upstream("127.0.0.1:1").unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let addr = serve(up, 0, Arc::clone(&stop)).unwrap();
        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        c.write_all(&[0x05, 0x01, METHOD_NO_AUTH]).unwrap();
        let mut r = [0u8; 2];
        c.read_exact(&mut r).unwrap();
        assert_eq!(r[1], METHOD_NONE);
        stop.store(true, Ordering::SeqCst);
    }
}
