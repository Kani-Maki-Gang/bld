use anyhow::Result;
use awc::ws::Frame;
use bld_config::BldConfig;
use bld_core::logger::Logger;
use bld_http::WebSock;
use bld_models::dtos::{SupervisorMessages, WorkerMessages};
use std::sync::Arc;
use tokio::sync::mpsc::{Receiver, Sender};
use tracing::{debug, error};

pub struct WorkerClient {
    logger: Logger,
    sock: WebSock,
}

impl WorkerClient {
    pub async fn connect(config: Arc<BldConfig>, logger: Logger) -> Result<Self> {
        let url = format!("{}/v1/ws-worker/", config.local.supervisor.base_url_ws());
        debug!("establishing web socket connection on {}", url);
        let sock = WebSock::connect(&url, None).await?;
        Ok(Self { logger, sock })
    }

    /// Forwards the messages of the runner to the supervisor and the replies of the supervisor
    /// to the runner. The reply channel closes with the connection, which lets a runner that
    /// waits for a reply continue.
    pub async fn run(
        mut self,
        mut worker_rx: Receiver<WorkerMessages>,
        replies_tx: Sender<SupervisorMessages>,
    ) -> Result<()> {
        self.sock.binary(&WorkerMessages::Ack).await?;
        self.sock
            .binary(&WorkerMessages::WhoAmI {
                pid: std::process::id(),
            })
            .await?;

        loop {
            tokio::select! {
                msg = worker_rx.recv() => {
                    // a closed channel means the runner is done, exit instead of
                    // keeping the process alive until the supervisor closes the socket
                    let Some(msg) = msg else {
                        return self.sock.close().await;
                    };
                    debug!("sending message to supervisor {:?}", msg);
                    self.sock.binary(&msg).await?;
                }
                res = self.sock.next() => {
                    let frame = res?;
                    match frame {
                        Frame::Text(bt) => {
                            let message = format!("{}", String::from_utf8_lossy(&bt));
                            self.logger.write_line(message).await?;
                        }
                        Frame::Binary(bt) => match serde_json::from_slice(&bt) {
                            Ok(reply) => {
                                debug!("received reply from supervisor {:?}", reply);
                                let _ = replies_tx.send(reply).await;
                            }
                            Err(e) => error!("invalid supervisor message, {e}"),
                        },
                        Frame::Close(_) => break,
                        _ => {}
                    }
                }
            }
        }

        Ok(())
    }
}
