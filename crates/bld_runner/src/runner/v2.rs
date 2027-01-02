use std::{collections::HashMap, fmt::Write, pin::Pin, sync::Arc, time::Duration};

use actix_web::rt::spawn;
use anyhow::{Result, anyhow, bail};
use bld_config::{
    BldConfig, SshUserAuth,
    definitions::{GET, PUSH},
};
use bld_core::{
    artifacts::Artifacts,
    context::Context,
    fs::FileSystem,
    logger::Logger,
    platform::{
        Image, Platform, SshAuthOptions, SshConnectOptions,
        builder::{PlatformBuilder, PlatformOptions},
    },
    regex::RegexCache,
    signals::{UnixSignal, UnixSignalMessage, UnixSignalsBackend},
};
use bld_models::dtos::{ExecClientMessage, WorkerMessages};
use bld_pkg::PackageManager;
use bld_sock::ExecClient;
use bld_utils::sync::IntoArc;
use futures::Future;
use tokio::{sync::mpsc::Sender, task::JoinHandle, time::sleep};
use tracing::debug;

use crate::{
    RunnerBuilder,
    external::v2::External,
    pipeline::v2::Pipeline,
    registry::v2::Registry,
    runner::activity::{RunActivity, SpawnedJobs},
    runs_on::v2::RunsOn,
    step::v2::{BuildStep, BuildStepExec},
};

type RecursiveFuture = Pin<Box<dyn Future<Output = Result<HashMap<String, String>>>>>;

struct Job {
    pub job_name: String,
    pub run_id: String,
    pub run_start_time: String,
    pub config: Arc<BldConfig>,
    pub logger: Arc<Logger>,
    pub fs: Arc<FileSystem>,
    pub pipeline: Arc<Pipeline>,
    pub context: Arc<Context>,
    pub platform: Option<Arc<Platform>>,
    pub package_manager: Arc<PackageManager>,
    pub artifacts: Arc<Artifacts>,
    pub activity: Arc<RunActivity>,
}

impl Job {
    pub async fn run(self) -> Result<Self> {
        let (_, steps) = self
            .pipeline
            .jobs
            .iter()
            .find(|(name, _)| **name == self.job_name)
            .ok_or_else(|| anyhow!("unable to find job with name {}", self.job_name))?;

        self.artifacts(None).await?;

        debug!("starting execution of pipeline steps");
        for step in steps.iter() {
            self.step(step).await?;
        }

        self.artifacts(Some(&self.job_name)).await?;

        Ok(self)
    }

    async fn exec(&self, exec: &BuildStepExec, working_dir: &Option<String>) -> Result<()> {
        match exec {
            BuildStepExec::Shell(cmd) => self.shell(working_dir, cmd).await,
            BuildStepExec::External { value } => self.external(value).await,
        }
    }

    async fn step(&self, step: &BuildStep) -> Result<()> {
        match step {
            BuildStep::One(exec) => self.exec(exec, &None).await?,
            BuildStep::Many {
                name,
                working_dir,
                exec,
            } => {
                if let Some(name) = name {
                    let mut message = String::new();
                    writeln!(message, "{:<15}: {name}", "Step")?;
                    self.logger.write_line(message).await?;
                }
                for exec in exec.iter() {
                    self.exec(exec, working_dir).await?
                }
                self.artifacts(name.as_ref().map(|x| x.as_str())).await?;
            }
        }
        Ok(())
    }

    async fn artifacts(&self, name: Option<&str>) -> Result<()> {
        debug!("executing artifact operation related for {:?}", name);

        let Some(platform) = self.platform.as_ref() else {
            bail!("no platform instance for runner");
        };

        for artifact in self
            .pipeline
            .artifacts
            .iter()
            .filter(|a| a.after.as_deref() == name)
        {
            let can_continue = artifact.method == *PUSH || artifact.method == *GET;

            if can_continue {
                self.logger
                    .write_line(format!(
                        "Copying artifacts from: {} into container to: {}",
                        artifact.from, artifact.to
                    ))
                    .await?;

                let result = match &artifact.method[..] {
                    PUSH => {
                        debug!("executing {PUSH} artifact operation");
                        platform.push(&artifact.from, &artifact.to).await
                    }
                    GET => {
                        debug!("executing {GET} artifact operation");
                        platform.get(&artifact.from, &artifact.to).await
                    }
                    _ => unreachable!(),
                };

                if !artifact.ignore_errors.unwrap_or_default() {
                    result?;
                }
            }
        }

        Ok(())
    }

    async fn external(&self, value: &str) -> Result<()> {
        debug!("starting execution of external section {value}");

        let Some(external) = self.pipeline.external.iter().find(|i| i.is(value)) else {
            self.local_external(&External::local(value)).await?;
            return Ok(());
        };

        match external.server.as_ref() {
            Some(server) => self.server_external(server, external).await?,
            None => self.local_external(external).await?,
        };

        Ok(())
    }

    async fn local_external(&self, details: &External) -> Result<()> {
        debug!("building runner for child pipeline");

        let Some(platform) = self.platform.as_ref() else {
            bail!("no platform instance for runner");
        };

        let variables = details.variables.clone();
        let environment = details.environment.clone();

        let runner = RunnerBuilder::default()
            .run_id(&self.run_id)
            .run_start_time(&self.run_start_time)
            .config(self.config.clone())
            .fs(self.fs.clone())
            .file(&details.pipeline)
            .logger(self.logger.clone())
            .env(environment.into_arc())
            .inputs(variables.into_arc())
            .context(self.context.clone())
            .platform(platform.clone())
            .package_manager(self.package_manager.clone())
            .artifacts(self.artifacts.clone())
            .activity(self.activity.clone())
            .is_child(true)
            .build()
            .await?;

        debug!("starting child pipeline runner");
        runner.run().await?;

        Ok(())
    }

    async fn server_external(&self, server: &str, details: &External) -> Result<()> {
        let variables = details.variables.clone();
        let environment = details.environment.clone();

        // The connection is opened as part of the wait, since an idle one isn't read and would
        // be closed by the server if the supervisor takes long to reply.
        let run = async {
            debug!("establishing web socket connection with server {}", server);
            let client = ExecClient::connect(
                self.config.clone(),
                server.to_owned(),
                self.logger.clone(),
                self.context.clone(),
            )
            .await?;

            debug!("sending message for pipeline execution over the web socket");
            client
                .run(ExecClientMessage::EnqueueRun {
                    name: details.pipeline.to_owned(),
                    env: Some(environment),
                    inputs: Some(variables),
                })
                .await
        };
        self.activity.wait(run).await.map(|_| ())
    }

    async fn shell(&self, working_dir: &Option<String>, command: &str) -> Result<()> {
        debug!("start execution of exec section for step");
        let Some(platform) = self.platform.as_ref() else {
            bail!("no platform instance for runner");
        };

        debug!("executing shell command {}", command);
        platform
            .shell(self.logger.clone(), working_dir, None, command)
            .await?;

        Ok(())
    }
}

struct RunningJob {
    name: String,
    handle: JoinHandle<Result<Job>>,
    logger: Arc<Logger>,
}

impl RunningJob {
    pub fn new(name: &str, handle: JoinHandle<Result<Job>>, logger: Arc<Logger>) -> Self {
        Self {
            name: name.to_owned(),
            handle,
            logger,
        }
    }
}

pub struct Runner {
    pub run_id: String,
    pub run_start_time: String,
    pub config: Arc<BldConfig>,
    pub signals: Option<UnixSignalsBackend>,
    pub logger: Arc<Logger>,
    pub regex_cache: Arc<RegexCache>,
    pub fs: Arc<FileSystem>,
    pub pipeline: Arc<Pipeline>,
    pub ipc: Arc<Option<Sender<WorkerMessages>>>,
    pub activity: Arc<RunActivity>,
    pub env: Arc<HashMap<String, String>>,
    pub context: Arc<Context>,
    pub platform: Option<Arc<Platform>>,
    pub package_manager: Arc<PackageManager>,
    pub artifacts: Arc<Artifacts>,
    pub is_child: bool,
    pub has_faulted: bool,
}

impl Runner {
    async fn register_start(&self) -> Result<()> {
        if !self.is_child {
            debug!("setting the pipeline as running in the execution context");
            self.context
                .set_pipeline_as_running(self.run_id.to_owned())
                .await?;
        }
        Ok(())
    }

    async fn register_completion(&self) -> Result<()> {
        if !self.is_child {
            debug!("setting state of root pipeline");
            if self.has_faulted {
                self.context
                    .set_pipeline_as_faulted(self.run_id.to_owned())
                    .await?;
            } else {
                self.context
                    .set_pipeline_as_finished(self.run_id.to_owned())
                    .await?;
            }
        }
        Ok(())
    }

    async fn create_platform(&mut self) -> Result<()> {
        let options = match &self.pipeline.runs_on {
            RunsOn::ContainerOrMachine(image) if image == "machine" => PlatformOptions::Machine,

            RunsOn::ContainerOrMachine(image) => PlatformOptions::Container {
                image: Image::Use(image),
                docker_url: None,
                volumes: Vec::new(),
            },

            RunsOn::Pull {
                image,
                pull,
                docker_url,
                registry,
            } => {
                let image = if pull.unwrap_or_default() {
                    match registry.as_ref() {
                        Some(Registry::FromConfig(value)) => {
                            Image::pull(image, self.config.registry(value))
                        }
                        Some(Registry::Full(config)) => Image::pull(image, Some(config)),
                        None => Image::pull(image, None),
                    }
                } else {
                    Image::Use(image)
                };
                PlatformOptions::Container {
                    docker_url: docker_url.as_deref(),
                    image,
                    volumes: Vec::new(),
                }
            }

            RunsOn::Build {
                name,
                tag,
                dockerfile,
                docker_url,
            } => PlatformOptions::Container {
                image: Image::build(name, dockerfile, tag),
                docker_url: docker_url.as_deref(),
                volumes: Vec::new(),
            },

            RunsOn::SshFromGlobalConfig { ssh_config } => {
                let config = self.config.ssh(ssh_config)?;
                let port = config.port.parse::<u16>()?;
                let auth = match &config.userauth {
                    SshUserAuth::Agent => SshAuthOptions::Agent,
                    SshUserAuth::Password { password } => SshAuthOptions::Password { password },
                    SshUserAuth::Keys {
                        public_key,
                        private_key,
                    } => SshAuthOptions::Keys {
                        public_key: public_key.as_deref(),
                        private_key,
                    },
                };
                PlatformOptions::Ssh(SshConnectOptions::new(
                    &config.host,
                    port,
                    &config.user,
                    auth,
                ))
            }

            RunsOn::Ssh(config) => {
                let port = config.port.parse::<u16>()?;
                let auth = match &config.userauth {
                    SshUserAuth::Agent => SshAuthOptions::Agent,
                    SshUserAuth::Password { password } => SshAuthOptions::Password { password },
                    SshUserAuth::Keys {
                        public_key,
                        private_key,
                    } => SshAuthOptions::Keys {
                        public_key: public_key.as_deref(),
                        private_key,
                    },
                };
                PlatformOptions::Ssh(SshConnectOptions::new(
                    &config.host,
                    port,
                    &config.user,
                    auth,
                ))
            }
        };

        let conn = self.context.get_conn();
        let platform = PlatformBuilder::default()
            .platform_id(&self.run_id)
            .config(self.config.clone())
            .options(options)
            .pipeline_env(&self.pipeline.environment)
            .env(self.env.clone())
            .logger(self.logger.clone())
            .conn(conn)
            .build()
            .await?;

        self.context.add_platform(platform.clone()).await?;
        self.platform = Some(platform);
        Ok(())
    }

    async fn dispose_platform(&self) -> Result<()> {
        let Some(platform) = self.platform.as_ref() else {
            bail!("no platform instance for runner");
        };
        if self.pipeline.dispose {
            debug!("executing dispose operations for platform");
            platform.dispose(self.is_child).await?;
        } else {
            debug!("keeping platform alive");
            platform.keep_alive().await?;
        }

        self.context.remove_platform(platform.id()).await
    }

    async fn ipc_send_completed(&self) -> Result<()> {
        if !self.is_child
            && let Some(ipc) = Option::as_ref(&self.ipc)
        {
            debug!("sending message to supervisor for a completed run");
            ipc.send(WorkerMessages::Completed).await?;
        }
        Ok(())
    }

    async fn info(&self) -> Result<()> {
        debug!("printing pipeline informantion");

        let mut message = String::new();

        if let Some(name) = &self.pipeline.name {
            writeln!(message, "{:<15}: {name}", "Name")?;
        }
        writeln!(message, "{:<15}: {}", "Runs on", self.pipeline.runs_on)?;
        writeln!(message, "{:<15}: 2", "Version")?;

        self.logger.write_line(message).await
    }

    async fn start(&mut self) -> Result<()> {
        self.create_platform().await?;
        self.register_start().await?;
        self.info().await?;
        Ok(())
    }

    async fn stop(&self) -> Result<()> {
        debug!("starting cleanup operations for runner");
        self.register_completion().await?;
        self.dispose_platform().await?;
        self.ipc_send_completed().await?;
        Ok(())
    }

    fn create_job(&self, name: &str, logger: Arc<Logger>) -> Job {
        Job {
            pipeline: self.pipeline.clone(),
            job_name: name.to_owned(),
            fs: self.fs.clone(),
            run_id: self.run_id.clone(),
            run_start_time: self.run_start_time.clone(),
            config: self.config.clone(),
            logger,
            context: self.context.clone(),
            platform: self.platform.clone(),
            package_manager: self.package_manager.clone(),
            artifacts: self.artifacts.clone(),
            activity: self.activity.clone(),
        }
    }

    async fn prepare_jobs(&self, spawned: &SpawnedJobs<'_>) -> Result<Vec<Option<RunningJob>>> {
        let mut jobs = Vec::new();
        for name in self.pipeline.jobs.keys() {
            self.logger
                .write_line(format!("{:<15}: {}", "Running job", name))
                .await?;
            let logger = Logger::in_memory().into_arc();
            let job = self.create_job(name, logger.clone());
            spawned.started().await;
            let handle = spawn(job.run());
            jobs.push(Some(RunningJob::new(name, handle, logger)));
        }
        Ok(jobs)
    }

    async fn run_first_job(&self) -> Result<()> {
        let Some(name) = self.pipeline.jobs.keys().next() else {
            bail!("unable to retrieve job");
        };
        debug!("found only one job so running it in the current context");
        self.create_job(name, self.logger.clone())
            .run()
            .await
            .map(|_| ())
    }

    async fn run_all_jobs(&self) -> Result<()> {
        let mut result = Ok(());
        let mut spawned = self.activity.spawn_jobs();
        let mut running_jobs = self.prepare_jobs(&spawned).await?;

        while running_jobs.iter().any(|x| x.is_some()) {
            spawned.release_finished().await;

            for job in running_jobs.iter_mut() {
                let is_finished = job
                    .as_ref()
                    .map(|x| x.handle.is_finished())
                    .unwrap_or_default();

                if is_finished {
                    let Some(running_job) = job.take() else {
                        continue;
                    };

                    let handle_result = running_job.handle.await.map_err(|e| anyhow!(e))?;
                    spawned.finished();

                    let message = if handle_result.is_ok() {
                        format!("{:<15}: {}", "Completed job", running_job.name)
                    } else {
                        format!("{:<15}: {}", "Erroneous job", running_job.name)
                    };

                    self.logger.write_line(message).await?;

                    self.logger
                        .write_line(running_job.logger.try_retrieve_output().await?)
                        .await?;

                    result = result.and(handle_result.map(|_| ()));
                }
            }

            sleep(Duration::from_millis(200)).await;
        }

        spawned.complete().await;

        result.map_err(|_| anyhow!("One or more jobs completed with errors"))
    }

    async fn jobs(&self) -> Result<()> {
        if self.pipeline.jobs.len() == 1 {
            self.run_first_job().await
        } else {
            self.run_all_jobs().await
        }
    }

    async fn execute(mut self) -> Result<HashMap<String, String>> {
        self.start().await?;

        // using let expression to log the errors and let an empty string be used
        // by the final print_error of main.

        let Err(e) = self.jobs().await else {
            self.stop().await?;
            return Ok(HashMap::new());
        };

        self.logger.write(e.to_string()).await?;
        self.has_faulted = true;
        self.stop().await?;
        bail!("")
    }

    pub async fn run(mut self) -> RecursiveFuture {
        Box::pin(async move {
            // Changing the value internally since the signals needs to be mutated
            // and child runners wont handle any unix signals.
            let signals = self.signals;
            self.signals = None;

            if self.is_child || signals.is_none() {
                return self.execute().await;
            }

            let context = self.context.clone();
            let logger = self.logger.clone();
            let mut signals = signals.unwrap();
            let runner_handle = spawn(self.execute());

            loop {
                sleep(Duration::from_millis(200)).await;

                if runner_handle.is_finished() {
                    break runner_handle.await?;
                }

                if let Ok(message) = signals.try_next() {
                    match message {
                        UnixSignalMessage {
                            signal: UnixSignal::SIGINT,
                            resp_tx,
                        }
                        | UnixSignalMessage {
                            signal: UnixSignal::SIGTERM,
                            resp_tx,
                        }
                        | UnixSignalMessage {
                            signal: UnixSignal::SIGQUIT,
                            resp_tx,
                        } => {
                            runner_handle.abort();

                            logger
                                .write_line(
                                    "Runner interruped. Starting graceful shutdown...".to_owned(),
                                )
                                .await?;

                            context.run_faulted().await?;

                            break resp_tx
                                .send(())
                                .map_err(|_| anyhow!("oneshot response sender dropped"))
                                .map(|_| HashMap::new());
                        }
                    }
                }
            }
        })
    }
}
