//! HttpBroker provider: dials targets on behalf of consumers (docs/PROTOCOL.md).

use std::time::Duration;

use pollmux::yamux::{Session, Stream};
use pollmux::{Conn, Error};
use tokio::net::TcpStream;

use crate::relay::{self, BrokerOptions};
use crate::tunnelproto;

pub struct Provider {
    pub opts: BrokerOptions,
    pub dial_timeout: Duration,
    pub scrub_headers: bool,
    provider_id: String,
}

impl Provider {
    pub fn new(opts: BrokerOptions) -> Provider {
        Provider {
            opts,
            dial_timeout: Duration::from_secs(10),
            scrub_headers: false,
            provider_id: tunnelproto::new_provider_id(),
        }
    }

    /// Serves until the broker speaks another protocol version.
    pub async fn run(&self) -> Error {
        let extra = [(tunnelproto::META_PROVIDER_ID, self.provider_id.as_str())];
        relay::reconnect_loop(&self.opts, || self.opts.connect(tunnelproto::ROLE_PROVIDER, &extra), |c| self.serve(c))
            .await
    }

    async fn serve(&self, conn: Conn) -> bool {
        let status = conn.status();
        // The broker opens streams towards the provider (§4).
        let sess = Session::server(conn);
        log::info!("connected to broker, accepting streams for {:?}", self.opts.endpoint);
        while let Ok(st) = sess.accept_stream().await {
            tokio::spawn(handle(st, self.dial_timeout, self.scrub_headers));
        }
        sess.close().await;
        status.transport_failed()
    }
}

async fn handle(mut st: Stream, dial_timeout: Duration, scrub: bool) {
    let target = match tunnelproto::read_target(&mut st).await {
        Ok(t) => t,
        Err(e) => {
            log::error!("failed to read target from stream: {e}");
            relay::close_without_data(st).await;
            return;
        }
    };
    let tcp = match tokio::time::timeout(dial_timeout, TcpStream::connect(target.as_str())).await {
        Ok(Ok(tcp)) => tcp,
        Ok(Err(e)) => {
            // A failed dial ends the stream with no data (§6.4).
            log::error!("failed to dial {target}: {e}");
            relay::close_without_data(st).await;
            return;
        }
        Err(_) => {
            log::error!("failed to dial {target}: timed out after {dial_timeout:?}");
            relay::close_without_data(st).await;
            return;
        }
    };
    log::debug!("handling stream to {target}");
    relay::pump(st, tcp, scrub).await;
}
