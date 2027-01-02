use std::{collections::HashMap, sync::Arc};

use anyhow::{Result, anyhow};
use awc::ws::{CloseCode, CloseReason, Frame};
use bld_config::BldConfig;
use bld_core::context::Context;
use bld_core::logger::Logger;
use bld_http::WebSock;
use bld_models::dtos::{ExecClientMessage, ExecServerMessage};
use tracing::{debug, error};

pub struct ExecClient {
    run_id: Option<String>,
    outputs: Option<HashMap<String, String>>,
    server: String,
    logger: Arc<Logger>,
    context: Arc<Context>,
    sock: WebSock,
}

impl ExecClient {
    pub async fn connect(
        config: Arc<BldConfig>,
        server: String,
        logger: Arc<Logger>,
        context: Arc<Context>,
    ) -> Result<Self> {
        let server_config = config.server(&server)?;
        let auth_path = config.auth_full_path(&server_config.name);
        let url = format!("{}/v1/ws-exec/", server_config.base_url_ws());

        debug!("establishing web socket connection on {}", url);

        let sock = WebSock::connect(&url, Some(&auth_path)).await?;

        Ok(Self {
            run_id: None,
            outputs: None,
            server,
            logger,
            context,
            sock,
        })
    }

    pub async fn run(mut self, message: ExecClientMessage) -> Result<HashMap<String, String>> {
        debug!("sending message to socket: {:?}", message);
        self.sock.text(&message).await?;

        let result = loop {
            let frame = match self.sock.next().await {
                Ok(frame) => frame,
                Err(e) => break Err(e),
            };
            match frame {
                Frame::Text(bt) => {
                    let message = String::from_utf8_lossy(&bt[..]);
                    let _ = self
                        .handle_server_message(&message)
                        .await
                        .map_err(|e| error!("{e}"));
                }
                Frame::Close(reason) => {
                    break run_result(&self.server, reason, self.outputs.take());
                }
                _ => {}
            }
        };

        if let Some(run_id) = &self.run_id {
            let _ = self
                .context
                .remove_remote_run(run_id)
                .await
                .map_err(|e| error!("{e}"));
        }

        result
    }

    async fn handle_server_message(&mut self, message: &str) -> Result<()> {
        let message: ExecServerMessage = serde_json::from_str(message)?;

        match message {
            ExecServerMessage::QueuedRun { run_id } => {
                self.run_id = Some(run_id.to_owned());
                self.context
                    .add_remote_run(self.server.to_owned(), run_id)
                    .await?;
            }

            ExecServerMessage::Log { content } => {
                self.logger.write_line(content).await?;
            }

            ExecServerMessage::Outputs { outputs } => {
                self.outputs = Some(outputs);
            }
        }

        Ok(())
    }
}

fn run_result(
    server: &str,
    reason: Option<CloseReason>,
    outputs: Option<HashMap<String, String>>,
) -> Result<HashMap<String, String>> {
    match (reason, outputs) {
        (Some(reason), _) if reason.code != CloseCode::Normal => Err(anyhow!(
            "remote run on server {server} failed{}",
            reason
                .description
                .map(|d| format!(": {d}"))
                .unwrap_or_default()
        )),
        (_, Some(outputs)) => Ok(outputs),
        (_, None) => Err(anyhow!(
            "remote run on server {server} ended without completing"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outputs() -> HashMap<String, String> {
        HashMap::from([("version".to_string(), "1.0".to_string())])
    }

    #[test]
    fn run_result_returns_outputs_on_normal_close() {
        let reason = Some(CloseCode::Normal.into());
        assert_eq!(run_result("s", reason, Some(outputs())).unwrap(), outputs());
        assert_eq!(run_result("s", None, Some(outputs())).unwrap(), outputs());
    }

    #[test]
    fn run_result_fails_on_error_close() {
        let reason = Some(CloseCode::Error.into());
        assert!(run_result("s", reason, Some(outputs())).is_err());
    }

    #[test]
    fn run_result_fails_on_normal_close_without_outputs() {
        let reason = Some(CloseCode::Normal.into());
        assert!(run_result("s", reason, None).is_err());
        assert!(run_result("s", None, None).is_err());
    }
}
