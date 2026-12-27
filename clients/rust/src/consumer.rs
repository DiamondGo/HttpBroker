//! HttpBroker consumer: a local SOCKS5 server tunnelling through the broker.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use pollmux::yamux::{Session, Stream};
use pollmux::{Conn, Error};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::relay::{self, BrokerOptions};
use crate::tunnelproto;

const SOCKS_VERSION: u8 = 5;
const CMD_CONNECT: u8 = 1;
const ATYP_IPV4: u8 = 1;
const ATYP_DOMAIN: u8 = 3;
const ATYP_IPV6: u8 = 4;
const REP_SUCCESS: u8 = 0;
const REP_GENERAL_FAILURE: u8 = 1;
const REP_COMMAND_NOT_SUPPORTED: u8 = 7;
const REP_ADDRESS_NOT_SUPPORTED: u8 = 8;

pub fn socks_reply(rep: u8) -> [u8; 10] {
    [SOCKS_VERSION, rep, 0, ATYP_IPV4, 0, 0, 0, 0, 0, 0]
}

/// Runs a no-auth SOCKS5 CONNECT handshake and returns the target in
/// host:port form, or `None` after answering a request it cannot serve.
pub async fn socks_handshake<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S) -> std::io::Result<Option<String>> {
    let mut head = [0u8; 2];
    s.read_exact(&mut head).await?;
    let mut methods = vec![0u8; head[1] as usize];
    s.read_exact(&mut methods).await?;
    if head[0] != SOCKS_VERSION || !methods.contains(&0) {
        s.write_all(&[SOCKS_VERSION, 0xFF]).await?;
        return Ok(None);
    }
    s.write_all(&[SOCKS_VERSION, 0]).await?;
    let mut req = [0u8; 4];
    s.read_exact(&mut req).await?;
    let host = match req[3] {
        ATYP_IPV4 => {
            let mut a = [0u8; 4];
            s.read_exact(&mut a).await?;
            Ipv4Addr::from(a).to_string()
        }
        ATYP_IPV6 => {
            let mut a = [0u8; 16];
            s.read_exact(&mut a).await?;
            Ipv6Addr::from(a).to_string()
        }
        ATYP_DOMAIN => {
            let n = s.read_u8().await?;
            let mut d = vec![0u8; n as usize];
            s.read_exact(&mut d).await?;
            String::from_utf8_lossy(&d).into_owned()
        }
        _ => {
            s.write_all(&socks_reply(REP_ADDRESS_NOT_SUPPORTED)).await?;
            return Ok(None);
        }
    };
    let port = s.read_u16().await?;
    if req[1] != CMD_CONNECT {
        s.write_all(&socks_reply(REP_COMMAND_NOT_SUPPORTED)).await?;
        return Ok(None);
    }
    Ok(Some(tunnelproto::join_host_port(&host, port)))
}

pub struct Consumer {
    pub opts: BrokerOptions,
    session: watch::Sender<Option<Session>>,
}

impl Consumer {
    pub fn new(opts: BrokerOptions) -> Consumer {
        Consumer { opts, session: watch::Sender::new(None) }
    }

    /// Serves SOCKS5 on `listener` until the broker speaks another protocol
    /// version.
    pub async fn run(&self, listener: TcpListener) -> Error {
        log::info!("SOCKS5 listener on {:?}", listener.local_addr());
        let accept = async {
            loop {
                match listener.accept().await {
                    Ok((sock, _)) => {
                        let session = self.session.subscribe();
                        tokio::spawn(handle_socks(sock, session));
                    }
                    Err(e) => {
                        log::warn!("SOCKS5 accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        };
        let broker =
            relay::reconnect_loop(&self.opts, || self.opts.connect(tunnelproto::ROLE_CONSUMER, &[]), |c| self.serve(c));
        tokio::select! {
            e = broker => e,
            () = accept => unreachable!(),
        }
    }

    async fn serve(&self, conn: Conn) -> bool {
        let status = conn.status();
        // The consumer opens streams towards the broker (§4).
        let sess = Session::client(conn);
        self.session.send_replace(Some(sess.clone()));
        log::info!("yamux session established, serving SOCKS5 for {:?}", self.opts.endpoint);
        sess.closed().await;
        self.session.send_replace(None);
        sess.close().await;
        status.transport_failed()
    }
}

/// Opens a tunnel stream to `target`, waiting for a broker session.
async fn open(session: &mut watch::Receiver<Option<Session>>, target: &str) -> Result<Stream, String> {
    let header = tunnelproto::encode_target(target)?;
    loop {
        let sess = session.wait_for(Option::is_some).await.map_err(|e| e.to_string())?.clone();
        let Some(sess) = sess else { continue };
        match sess.open_stream().await {
            Ok(mut st) => {
                st.write_all(&header).await.map_err(|e| e.to_string())?;
                return Ok(st);
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

async fn handle_socks(mut sock: TcpStream, mut session: watch::Receiver<Option<Session>>) {
    let target = match socks_handshake(&mut sock).await {
        Ok(Some(t)) => t,
        Ok(None) => return,
        Err(e) => {
            log::debug!("SOCKS5 handshake failed: {e}");
            return;
        }
    };
    let st = match open(&mut session, &target).await {
        Ok(st) => st,
        Err(e) => {
            log::error!("failed to open tunnel stream to {target}: {e}");
            let _ = sock.write_all(&socks_reply(REP_GENERAL_FAILURE)).await;
            return;
        }
    };
    // Success is reported before the provider dials (§6.2).
    if sock.write_all(&socks_reply(REP_SUCCESS)).await.is_err() {
        st.reset();
        return;
    }
    log::debug!("opened tunnel stream to {target}");
    relay::pump(st, sock, false).await;
}
