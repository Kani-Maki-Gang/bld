use crate::{command::BldCommand, signals::CommandSignals};
use actix_web::rt::{System, spawn};
use anyhow::Result;
use bld_config::BldConfig;
use bld_core::{artifacts::ArtifactsStore, context::Context, fs::FileSystem, logger::Logger};
use bld_models::{
    new_connection_pool,
    pipeline_runs::{self, PR_STATE_FAULTED},
};
use bld_pkg::PackageManager;
use bld_runner::RunnerBuilder;
use bld_sock::WorkerClient;
use bld_utils::{sync::IntoArc, variables::parse_variables};
use chrono::Utc;
use clap::Args;
use futures::join;
use tokio::sync::mpsc::channel;
use tracing::error;

#[derive(Args)]
#[command(
    about = "A sub command that creates a worker process for a bld server in order to run a file."
)]
pub struct WorkerCommand {
    #[arg(long = "verbose", help = "Sets the level of verbosity")]
    verbose: bool,

    #[arg(
        short = 'p',
        long = "pipeline",
        required = true,
        help = "The file id in the current bld server instance"
    )]
    pipeline: String,

    #[arg(
        short = 'r',
        long = "run-id",
        required = true,
        help = "The target run id"
    )]
    run_id: String,

    #[arg(
        short = 'i',
        long = "input",
        help = "Define value for an input variable. Can be used multiple times"
    )]
    inputs: Vec<String>,

    #[arg(
        short = 'e',
        long = "environment",
        help = "Define value for an environment variable. Can be used multiple times"
    )]
    env: Vec<String>,
}

impl BldCommand for WorkerCommand {
    fn verbose(&self) -> bool {
        self.verbose
    }

    fn exec(self) -> Result<()> {
        System::new().block_on(async move {
            let config = BldConfig::load().await?.into_arc();
            let socket_cfg = config.clone();

            let pipeline = self.pipeline.into_arc();
            let run_id = self.run_id.into_arc();
            let inputs = parse_variables(&self.inputs).into_arc();
            let env = parse_variables(&self.env).into_arc();

            let conn = new_connection_pool(config.clone()).await?.into_arc();
            let start_date = Utc::now().naive_utc();
            pipeline_runs::update_start_date(conn.as_ref(), &run_id, &start_date).await?;
            let start_date = start_date.format("%F %X").to_string();
            let fs = FileSystem::Server {
                config: config.clone(),
                conn: conn.clone(),
            }
            .into_arc();

            let package_manager = PackageManager::new(config.clone()).into_arc();
            let artifacts_store = ArtifactsStore::Server(conn.clone());

            let (worker_tx, worker_rx) = channel(4096);
            let (replies_tx, replies_rx) = channel(16);
            let worker_tx = Some(worker_tx).into_arc();
            let logger = Logger::file(config.clone(), &run_id).await?.into_arc();
            let context = Context::server(config.clone(), conn.clone(), &run_id).into_arc();
            let (cmd_signals, signals_rx) = CommandSignals::new()?;

            let socket_handle = spawn(async move {
                let Ok(client) = WorkerClient::connect(socket_cfg, Logger::shell())
                    .await
                    .inspect_err(|e| error!("{e}"))
                else {
                    return;
                };
                let _ = client
                    .run(worker_rx, replies_tx)
                    .await
                    .inspect_err(|e| error!("{e}"));
            });

            let runner_handle = spawn(async move {
                match RunnerBuilder::default()
                    .run_id(&run_id)
                    .run_start_time(&start_date)
                    .config(config)
                    .fs(fs)
                    .file(&pipeline)
                    .logger(logger)
                    .env(env)
                    .inputs(inputs)
                    .context(context)
                    .ipc(worker_tx)
                    .supervisor_replies(replies_rx)
                    .signals(signals_rx)
                    .package_manager(package_manager)
                    .artifacts_store(artifacts_store)
                    .build()
                    .await
                {
                    Ok(runner) => {
                        if let Err(e) = runner.run().await {
                            error!("error with runner, {e}");
                        }
                    }
                    Err(e) => {
                        let _ =
                            pipeline_runs::update_state(conn.as_ref(), &run_id, PR_STATE_FAULTED)
                                .await
                                .inspect_err(|e| {
                                    error!(
                                        "unable set pipeline as faulted due to {}",
                                        e.to_string()
                                    )
                                });
                        error!("failed on building the runner, {e}")
                    }
                }

                let _ = cmd_signals.stop().await;
            });

            let _ = join!(socket_handle, runner_handle);

            Ok(())
        })
    }
}
