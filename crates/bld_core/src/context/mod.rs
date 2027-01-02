pub mod local;
pub mod run;
pub mod server;

use crate::platform::Platform;
use anyhow::{Result, anyhow};
use bld_config::BldConfig;
use bld_models::pipeline_run_containers::PipelineRunContainers;
use run::RemoteRun;
use sea_orm::DatabaseConnection;
use std::sync::Arc;
use tokio::sync::mpsc::{Sender, channel};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use self::local::{LocalContextBackend, LocalContextMessage};
use self::server::{ServerContextBackend, ServerContextMessage};

pub enum Context {
    Server {
        tx: Sender<ServerContextMessage>,
        conn: Arc<DatabaseConnection>,
        token: CancellationToken,
    },
    Local {
        tx: Sender<LocalContextMessage>,
        token: CancellationToken,
    },
    Mock {
        token: CancellationToken,
    },
}

impl Context {
    pub fn server(config: Arc<BldConfig>, pool: Arc<DatabaseConnection>, run_id: &str) -> Self {
        let (tx, rx) = channel(4096);
        ServerContextBackend::new(config, pool.clone(), run_id, rx).receive();
        Self::Server {
            tx,
            conn: pool.clone(),
            token: CancellationToken::new(),
        }
    }

    pub fn local(config: Arc<BldConfig>) -> Self {
        let (tx, rx) = channel(4096);
        LocalContextBackend::new(config, rx).receive();
        Self::Local {
            tx,
            token: CancellationToken::new(),
        }
    }

    pub fn mock() -> Self {
        Self::Mock {
            token: CancellationToken::new(),
        }
    }

    fn token(&self) -> &CancellationToken {
        match self {
            Self::Server { token, .. } | Self::Local { token, .. } | Self::Mock { token } => token,
        }
    }

    pub fn cancel(&self) {
        self.token().cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.token().is_cancelled()
    }

    pub async fn cancelled(&self) {
        self.token().cancelled().await
    }

    pub fn get_conn(&self) -> Option<Arc<DatabaseConnection>> {
        match self {
            Self::Local { .. } => None,
            Self::Server { conn, .. } => Some(conn.clone()),
            Self::Mock { .. } => None,
        }
    }

    pub async fn add_remote_run(&self, server: String, run_id: String) -> Result<()> {
        let remote_run = RemoteRun::new(server, run_id);
        match self {
            Self::Server { tx, .. } => tx
                .send(ServerContextMessage::AddRemoteRun(remote_run))
                .await
                .map_err(|e| anyhow!(e)),
            Self::Local { tx, .. } => tx
                .send(LocalContextMessage::AddRemoteRun(remote_run))
                .await
                .map_err(|e| anyhow!(e)),
            Self::Mock { .. } => Ok(()),
        }
    }

    pub async fn remove_remote_run(&self, run_id: &str) -> Result<()> {
        match self {
            Self::Server { tx, .. } => tx
                .send(ServerContextMessage::RemoveRemoteRun(run_id.to_owned()))
                .await
                .map_err(|e| anyhow!(e)),
            Self::Local { tx, .. } => tx
                .send(LocalContextMessage::RemoveRemoteRun(run_id.to_owned()))
                .await
                .map_err(|e| anyhow!(e)),
            Self::Mock { .. } => Ok(()),
        }
    }

    pub async fn add_platform(&self, platform: Arc<Platform>) -> Result<()> {
        match self {
            Self::Server { tx, .. } => tx
                .send(ServerContextMessage::AddPlatform(platform))
                .await
                .map_err(|e| anyhow!(e)),
            Self::Local { tx, .. } => tx
                .send(LocalContextMessage::AddPlatform(platform))
                .await
                .map_err(|e| anyhow!(e)),
            Self::Mock { .. } => Ok(()),
        }
    }

    pub async fn remove_platform(&self, platform_id: &str) -> Result<()> {
        match self {
            Self::Server { tx, .. } => tx
                .send(ServerContextMessage::RemovePlatform(
                    platform_id.to_string(),
                ))
                .await
                .map_err(|e| anyhow!(e)),
            Self::Local { tx, .. } => tx
                .send(LocalContextMessage::RemovePlatform(platform_id.to_string()))
                .await
                .map_err(|e| anyhow!(e)),
            Self::Mock { .. } => Ok(()),
        }
    }

    pub async fn set_pipeline_as_running(&self, run_id: String) -> Result<()> {
        let Self::Server { tx, .. } = self else {
            return Ok(());
        };

        tx.send(ServerContextMessage::SetPipelineAsRunning(run_id))
            .await
            .map_err(|e| anyhow!("{e}"))
    }

    pub async fn set_pipeline_as_waiting(&self, run_id: String) -> Result<()> {
        let Self::Server { tx, .. } = self else {
            return Ok(());
        };

        tx.send(ServerContextMessage::SetPipelineAsWaiting(run_id))
            .await
            .map_err(|e| anyhow!("{e}"))
    }

    pub async fn set_pipeline_as_finished(&self, run_id: String) -> Result<()> {
        let Self::Server { tx, .. } = self else {
            return Ok(());
        };

        tx.send(ServerContextMessage::SetPipelineAsFinished(run_id))
            .await
            .map_err(|e| anyhow!("{e}"))
    }

    pub async fn set_pipeline_as_faulted(&self, run_id: String) -> Result<()> {
        let Self::Server { tx, .. } = self else {
            return Ok(());
        };

        tx.send(ServerContextMessage::SetPipelineAsFaulted(run_id))
            .await
            .map_err(|e| anyhow!("{e}"))
    }

    pub async fn add_container(
        &self,
        container_id: String,
    ) -> Result<Option<PipelineRunContainers>> {
        let Self::Server { tx, .. } = self else {
            return Ok(None);
        };

        let (resp_tx, resp_rx) = oneshot::channel();

        tx.send(ServerContextMessage::AddContainer {
            container_id,
            resp_tx,
        })
        .await
        .map_err(|e| anyhow!(e.to_string()))?;

        resp_rx.await.map_err(|e| anyhow!("{e}"))
    }

    pub async fn set_container_as_removed(&self, id: String) -> Result<()> {
        let Self::Server { tx, .. } = self else {
            return Ok(());
        };

        tx.send(ServerContextMessage::SetContainerAsRemoved(id))
            .await
            .map_err(|e| anyhow!("{e}"))
    }

    pub async fn set_container_as_faulted(&self, id: String) -> Result<()> {
        let Self::Server { tx, .. } = self else {
            return Ok(());
        };

        tx.send(ServerContextMessage::SetContainerAsFaulted(id))
            .await
            .map_err(|e| anyhow!("{e}"))
    }

    pub async fn keep_alive(&self, id: String) -> Result<()> {
        let Self::Server { tx, .. } = self else {
            return Ok(());
        };

        tx.send(ServerContextMessage::KeepAliveContainer(id))
            .await
            .map_err(|e| anyhow!("{e}"))
    }

    pub async fn run_faulted(&self) -> Result<()> {
        if matches!(self, Self::Mock { .. }) {
            return Ok(());
        }

        let (resp_tx, resp_rx) = oneshot::channel();

        match self {
            Self::Server { tx, .. } => tx
                .send(ServerContextMessage::RunFaulted(resp_tx))
                .await
                .map_err(|e| anyhow!(e))?,
            Self::Local { tx, .. } => tx
                .send(LocalContextMessage::RunFaulted(resp_tx))
                .await
                .map_err(|e| anyhow!(e))?,
            Self::Mock { .. } => unreachable!(),
        }

        resp_rx.await.map_err(|e| anyhow!(e))
    }
}
