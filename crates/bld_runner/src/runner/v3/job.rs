use std::{collections::HashMap, fmt::Write, path::Path, sync::Arc};

use anyhow::{Result, anyhow, bail};
use bld_config::{BldConfig, SshUserAuth};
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
};
use bld_models::dtos::ExecClientMessage;
use bld_pkg::PackageManager;
use bld_sock::ExecClient;
use bld_utils::sync::IntoArc;
use regex::Regex;
use tokio::task::JoinHandle;
use tracing::{debug, error};

use crate::{
    RunnerBuilder,
    artifacts::v3::{DownloadArtifact, UploadArtifact},
    expr::v3::{
        context::{CommonReadonlyRuntimeExprContext, START_OF_RUN_WCTX},
        exec::{CommonExprExecutor, eval_all_expressions, eval_all_expressions_map},
        traits::EvalExpr,
    },
    external::v3::External,
    job::v3::Job,
    pipeline::v3::Pipeline,
    registry::v3::Registry,
    runner::{
        activity::RunActivity,
        v3::state::{JobState, RootState, State},
    },
    runs_on::v3::RunsOn,
    scalar::ScalarValue,
    step::v3::{ShellCommand, Step},
};

pub struct JobRunnerOptions<S: RootState> {
    pub job_name: String,
    pub logger: Arc<Logger>,
    pub config: Arc<BldConfig>,
    pub fs: Arc<FileSystem>,
    pub run_ctx: Arc<Context>,
    pub pipeline: Arc<Pipeline>,
    pub regex_cache: Arc<RegexCache>,
    pub expr_regex: Arc<Regex>,
    pub expr_rctx: Arc<CommonReadonlyRuntimeExprContext>,
    pub package_manager: Arc<PackageManager>,
    pub artifacts: Arc<Artifacts>,
    pub activity: Arc<RunActivity>,
    pub state: S,
}

pub struct JobRunner<S: RootState> {
    pub options: JobRunnerOptions<S>,
    pub platform: Option<Arc<Platform>>,
    pub runs_on: RunsOn,
    pub working_dir: Option<String>,
    pub outputs: HashMap<String, String>,
}

impl<S: RootState> JobRunner<S> {
    pub async fn new(mut options: JobRunnerOptions<S>) -> Result<Self> {
        let cloned_pipeline = options.pipeline.clone();
        let (_, job) = cloned_pipeline
            .jobs
            .iter()
            .find(|(name, _)| **name == options.job_name)
            .ok_or_else(|| anyhow!("unable to find job with name {}", options.job_name))
            .inspect_err(|e| {
                options.state.update_state(State::Failed {
                    error: e.to_string(),
                })
            })?;

        // Extending the provided expr_rctx with the currents job's internally evaluated scope
        options.expr_rctx = Self::extend_expr_rctx(job, &options)?;

        // Evaluate the runs_on value before building the job platform
        let runs_on = Self::resolve_runs_on(job, &options)?;

        let working_dir = job.working_dir.clone();

        // The platform is built once the job's condition is known to be true, see `run`.
        // This keeps a skipped job from ever starting a container.
        Ok(JobRunner {
            options,
            platform: None,
            runs_on,
            working_dir,
            outputs: HashMap::new(),
        })
    }

    fn extend_expr_rctx(
        job: &Job,
        options: &JobRunnerOptions<S>,
    ) -> Result<Arc<CommonReadonlyRuntimeExprContext>> {
        if job.env.is_empty() {
            return Ok(options.expr_rctx.clone());
        }

        let exec = CommonExprExecutor::new(
            options.pipeline.as_ref(),
            options.expr_rctx.as_ref(),
            &START_OF_RUN_WCTX,
        );
        let job_env = eval_all_expressions_map(&exec, &options.expr_regex, &job.env)?;

        let mut env = (*options.expr_rctx.env).clone();
        env.extend(job_env);

        let expr_rctx = options
            .expr_rctx
            .clone_with(|x| x.env = env.into_arc())
            .into_arc();

        Ok(expr_rctx)
    }

    fn platform(&self) -> Result<&Arc<Platform>> {
        self.platform
            .as_ref()
            .ok_or_else(|| anyhow!("the job's platform hasn't been built yet"))
    }

    pub fn is_skipped(&self) -> Option<&str> {
        let State::Skipped { reason } = self.options.state.get_state() else {
            return None;
        };
        Some(reason)
    }

    fn resolve_runs_on(job: &Job, options: &JobRunnerOptions<S>) -> Result<RunsOn> {
        let exec = CommonExprExecutor::new(
            options.pipeline.as_ref(),
            options.expr_rctx.as_ref(),
            &START_OF_RUN_WCTX,
        );

        job.runs_on
            .resolve(|value| eval_all_expressions(&exec, &options.expr_regex, value))
    }

    pub async fn run(mut self) -> Result<Self> {
        let pipeline = self.options.pipeline.clone();
        let (_, job) = pipeline
            .jobs
            .iter()
            .find(|(name, _)| **name == self.options.job_name)
            .ok_or_else(|| anyhow!("unable to find job with name {}", self.options.job_name))
            .inspect_err(|e| {
                self.options.state.update_state(State::Failed {
                    error: e.to_string(),
                })
            })?;

        if !self.condition(job.condition.as_deref())? {
            debug!("condition failed, skiping job");
            self.options.state.update_state(State::Skipped {
                reason: format!(
                    "conditional check {} is false",
                    job.condition.as_deref().unwrap_or_default()
                ),
            });
            return Ok(self);
        }

        self.info().await?;

        let run_ctx = self.options.run_ctx.clone();
        if run_ctx.is_cancelled() {
            let error = anyhow!("job was cancelled");
            self.options.state.update_state(State::Failed {
                error: error.to_string(),
            });
            return Err(error);
        }

        if self.platform.is_none() {
            let platform = build_platform(
                &self.runs_on,
                &job.internal_id,
                job.shell.clone(),
                self.options.config.clone(),
                self.options.logger.clone(),
                self.options.run_ctx.clone(),
                self.options.expr_rctx.clone(),
            )
            .await?;
            self.platform = Some(platform);
        }

        self.options.state.update_state(State::Running);

        debug!("starting execution of pipeline steps");

        let result = tokio::select! {
            biased;
            _ = run_ctx.cancelled() => Err(anyhow!("job was cancelled")),
            result = self.run_job_steps(job) => result,
        }
        .and_then(|_| self.resolve_outputs(job).map(|x| self.outputs = x));

        if let Err(e) = self.dispose_platform(job).await {
            error!("unable to dispose the platform: {e}");
        }

        result
            .inspect(|_| self.options.state.update_state(State::Completed))
            .inspect_err(|e| {
                self.options.state.update_state(State::Failed {
                    error: e.to_string(),
                })
            })
            .map(|_| self)
    }

    fn resolve_outputs(&mut self, job: &Job) -> Result<HashMap<String, String>> {
        let expr_exec = CommonExprExecutor::new(
            self.options.pipeline.as_ref(),
            self.options.expr_rctx.as_ref(),
            &self.options.state,
        );
        let outputs = job.outputs_map();
        eval_all_expressions_map(&expr_exec, &self.options.expr_regex, &outputs)
    }

    async fn run_job_steps(&mut self, job: &Job) -> Result<()> {
        let Some(strategy) = job.strategy.as_ref() else {
            for step in job.steps.iter() {
                self.run_step(step, None).await?;
            }
            return Ok(());
        };

        // The job's strategy is resolved before any of its steps have run, so the same
        // start of run limits as runs_on apply to it.
        let exec = CommonExprExecutor::new(
            self.options.pipeline.as_ref(),
            self.options.expr_rctx.as_ref(),
            &START_OF_RUN_WCTX,
        );
        let combinations = strategy.combinations(&exec)?;
        let fail_fast = strategy.resolve_fail_fast(&exec)?;

        let mut errors: Vec<String> = Vec::new();
        for combination in combinations {
            for step in job.steps.iter() {
                if let Err(e) = self.run_step(step, Some(&combination)).await {
                    if fail_fast {
                        return Err(e);
                    }
                    errors.push(e.to_string());
                    break;
                }
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow!(errors.join("\n")))
        }
    }

    async fn run_step(
        &mut self,
        step: &Step,
        job_matrix: Option<&HashMap<String, ScalarValue>>,
    ) -> Result<()> {
        let Some(strategy) = step.strategy() else {
            if let Some(job_matrix) = job_matrix {
                self.options.state.set_matrix(job_matrix.clone());
            }
            return self.step(step).await;
        };

        let exec = CommonExprExecutor::new(
            self.options.pipeline.as_ref(),
            self.options.expr_rctx.as_ref(),
            &self.options.state,
        );
        let combinations = strategy.combinations(&exec)?;
        let fail_fast = strategy.resolve_fail_fast(&exec)?;

        let mut errors: Vec<String> = Vec::new();
        for combination in combinations {
            let mut merged = job_matrix.cloned().unwrap_or_default();
            merged.extend(combination);
            self.options.state.set_matrix(merged);
            if let Err(e) = self.step(step).await {
                if fail_fast {
                    return Err(e);
                }
                errors.push(e.to_string());
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(anyhow!(errors.join("\n")))
        }
    }

    async fn info(&self) -> Result<()> {
        debug!("printing job informantion");
        self.options
            .logger
            .write_line(format!("{:<15}: {}", "Runs on", self.runs_on))
            .await
    }

    async fn step(&mut self, step: &Step) -> Result<()> {
        let result = match self.condition(step.condition()) {
            Ok(true) => {
                self.options
                    .state
                    .update_node_state(step.id(), State::Running);
                match step {
                    Step::ComplexSh(complex) => self.complex_shell(complex).await,
                    Step::ExternalFile(external) => self.external(external).await,
                    Step::DownloadArtifact(download) => self.download_artifact(download).await,
                    Step::UploadArtifact(upload) => self.upload_artifact(upload).await,
                }
            }
            Ok(false) => {
                debug!("condition failed, skiping step");
                return Ok(());
            }
            Err(e) => Err(e),
        };

        result
            .inspect(|_| {
                self.options
                    .state
                    .update_node_state(step.id(), State::Completed)
            })
            .inspect_err(|e| {
                self.options.state.update_node_state(
                    step.id(),
                    State::Failed {
                        error: e.to_string(),
                    },
                )
            })
    }

    async fn step_name(&mut self, name: Option<&String>) -> Result<()> {
        if let Some(name) = name {
            let name = self.eval_all_expr(name)?;
            let mut message = String::new();
            writeln!(message, "{:<15}: {name}", "Step")?;
            self.options.logger.write_line(message).await?;
        }
        Ok(())
    }

    async fn complex_shell(&mut self, complex: &ShellCommand) -> Result<()> {
        self.step_name(complex.name.as_ref()).await?;
        self.shell(&complex.id, &complex.working_dir, &complex.run)
            .await?;
        Ok(())
    }

    async fn external(&mut self, external: &External) -> Result<()> {
        self.step_name(external.name.as_ref()).await?;

        let uses = self.eval_all_expr(&external.uses)?;
        let server = external
            .server
            .as_deref()
            .map(|server| self.eval_all_expr(server))
            .transpose()?;

        debug!("calling external pipeline or action {uses}");

        match server {
            Some(server) => self.server_external(&server, &uses, external).await?,
            None => self.local_external(&uses, external).await?,
        };

        Ok(())
    }

    fn resolve_artifact_path(&mut self, path: &str) -> Result<String> {
        let path = self.eval_all_expr(path)?;
        match self.resolve_working_dir(&None)? {
            Some(wd) if Path::new(&path).is_relative() => {
                Ok(Path::new(&wd).join(&path).display().to_string())
            }
            _ => Ok(path),
        }
    }

    async fn download_artifact(&mut self, download: &DownloadArtifact) -> Result<()> {
        let local_path = self.resolve_artifact_path(&download.to)?;
        self.options
            .artifacts
            .download(self.platform()?.clone(), &download.download, &local_path)
            .await
    }

    async fn upload_artifact(&mut self, upload: &UploadArtifact) -> Result<()> {
        let local_path = self.resolve_artifact_path(&upload.upload)?;
        let name = self.eval_all_expr(&upload.name)?;
        self.options
            .artifacts
            .upload(self.platform()?.clone(), &name, &local_path)
            .await
    }

    async fn local_external(&mut self, uses: &str, details: &External) -> Result<()> {
        debug!("building runner for child file");

        let inputs = self.variables_external(&details.with_as_text())?;
        let env = self.variables_external(&details.env)?;

        let runner = RunnerBuilder::default()
            .run_id(&self.options.expr_rctx.run_id)
            .run_start_time(&self.options.expr_rctx.run_start_time)
            .config(self.options.config.clone())
            .fs(self.options.fs.clone())
            .file(uses)
            .logger(self.options.logger.clone())
            .env(env.into_arc())
            .inputs(inputs.into_arc())
            .context(self.options.run_ctx.clone())
            .platform(self.platform()?.clone())
            .regex_cache(self.options.regex_cache.clone())
            .package_manager(self.options.package_manager.clone())
            .artifacts(self.options.artifacts.clone())
            .working_dir(self.resolve_working_dir(&None)?)
            .activity(self.options.activity.clone())
            .is_child(true)
            .build()
            .await?;

        debug!("starting child file runner");
        let outputs = runner.run().await?;

        // A step with a strategy runs once per combination, each producing a different
        // map, so no single map is representative and none is stored.
        if details.strategy.is_none() {
            self.options.state.set_outputs(&details.id, outputs)?;
        }

        Ok(())
    }

    async fn server_external(
        &mut self,
        server: &str,
        uses: &str,
        details: &External,
    ) -> Result<()> {
        let inputs = self.variables_external(&details.with_as_text())?;
        let env = self.variables_external(&details.env)?;

        // The connection is opened as part of the wait, since an idle one isn't read and would
        // be closed by the server if the supervisor takes long to reply.
        let run = async {
            debug!("establishing web socket connection with server {}", server);
            let client = ExecClient::connect(
                self.options.config.clone(),
                server.to_owned(),
                self.options.logger.clone(),
                self.options.run_ctx.clone(),
            )
            .await?;

            debug!("sending message for pipeline execution over the web socket");
            client
                .run(ExecClientMessage::EnqueueRun {
                    name: uses.to_owned(),
                    env: Some(env),
                    inputs: Some(inputs),
                })
                .await
        };
        let outputs = self.options.activity.wait(run).await?;

        if details.strategy.is_none() {
            self.options.state.set_outputs(&details.id, outputs)?;
        }

        Ok(())
    }

    fn variables_external(
        &mut self,
        vars: &HashMap<String, String>,
    ) -> Result<HashMap<String, String>> {
        let expr_exec = CommonExprExecutor::new(
            self.options.pipeline.as_ref(),
            self.options.expr_rctx.as_ref(),
            &self.options.state,
        );
        eval_all_expressions_map(&expr_exec, &self.options.expr_regex, vars)
    }

    fn resolve_working_dir(&mut self, working_dir: &Option<String>) -> Result<Option<String>> {
        let working_dir = working_dir
            .as_deref()
            .or(self.working_dir.as_deref())
            .map(str::to_owned);
        working_dir.map(|wd| self.eval_all_expr(&wd)).transpose()
    }

    async fn shell(
        &mut self,
        step_id: &str,
        working_dir: &Option<String>,
        command: &str,
    ) -> Result<()> {
        debug!("start execution of exec section for step");
        debug!("executing shell command {}", command);

        let command = self.eval_all_expr(command)?;
        let working_dir = self.resolve_working_dir(working_dir)?;

        debug!("sending command to platform");
        let outputs = self
            .platform()?
            .shell(self.options.logger.clone(), &working_dir, None, &command)
            .await?;

        self.options.state.set_outputs(step_id, outputs)?;

        Ok(())
    }

    fn condition(&self, condition: Option<&str>) -> Result<bool> {
        let expr_exec = CommonExprExecutor::new(
            self.options.pipeline.as_ref(),
            self.options.expr_rctx.as_ref(),
            &self.options.state,
        );
        self.eval_condition(&expr_exec, condition)
    }

    fn eval_condition<'a, E: EvalExpr<'a>>(
        &self,
        expr_exec: &E,
        condition: Option<&'a str>,
    ) -> Result<bool> {
        let Some(condition) = condition else {
            return Ok(true);
        };

        debug!("evaluating condition {condition} for step");

        let matches = self.options.expr_regex.find_iter(condition);

        if matches.count() > 1 {
            bail!("more than one condition found for step");
        };

        let value = expr_exec.eval(condition.trim())?;
        value.try_into()
    }

    fn eval_all_expr(&mut self, value: &str) -> Result<String> {
        let expr_exec = CommonExprExecutor::new(
            self.options.pipeline.as_ref(),
            self.options.expr_rctx.as_ref(),
            &self.options.state,
        );

        eval_all_expressions(&expr_exec, &self.options.expr_regex, value)
    }

    async fn dispose_platform(&self, job: &Job) -> Result<()> {
        if job.dispose {
            debug!("executing dispose operations for platform");
            self.platform()?.dispose(false).await?;
        } else {
            debug!("keeping platform alive");
            self.platform()?.keep_alive().await?;
        }
        self.options
            .run_ctx
            .remove_platform(self.platform()?.id())
            .await
    }
}

pub struct RunningJob {
    pub name: String,
    pub handle: JoinHandle<Result<JobRunner<JobState>>>,
    pub logger: Arc<Logger>,
}

impl RunningJob {
    pub fn new(
        name: &str,
        handle: JoinHandle<Result<JobRunner<JobState>>>,
        logger: Arc<Logger>,
    ) -> Self {
        Self {
            name: name.to_owned(),
            handle,
            logger,
        }
    }
}

pub async fn build_platform(
    runs_on: &RunsOn,
    job_internal_id: &str,
    shell: Option<String>,
    config: Arc<BldConfig>,
    logger: Arc<Logger>,
    run_ctx: Arc<Context>,
    expr_rctx: Arc<CommonReadonlyRuntimeExprContext>,
) -> Result<Arc<Platform>> {
    let volumes = runs_on.volumes().to_vec();
    let conn = run_ctx.get_conn();
    let mut builder = PlatformBuilder::default()
        .config(config.clone())
        .pipeline_env(expr_rctx.env.as_ref())
        .env(expr_rctx.env.clone())
        .shell(shell)
        .logger(logger.clone())
        .conn(conn);

    match runs_on {
        RunsOn::ContainerOrMachine(image) if image == "machine" => {
            builder = builder
                .platform_id(job_internal_id)
                .options(PlatformOptions::Machine);
        }

        RunsOn::ContainerOrMachine(image) => {
            builder = builder
                .platform_id(&expr_rctx.run_id)
                .options(PlatformOptions::Container {
                    image: Image::Use(image),
                    docker_url: None,
                    volumes,
                });
        }

        RunsOn::Pull {
            image,
            pull,
            docker_url,
            registry,
            volumes: _,
        } => {
            let image = if pull.unwrap_or_default() {
                match registry.as_ref() {
                    Some(Registry::FromConfig(value)) => Image::pull(image, config.registry(value)),
                    Some(Registry::Full(config)) => Image::pull(image, Some(config)),
                    None => Image::pull(image, None),
                }
            } else {
                Image::Use(image)
            };
            builder = builder
                .platform_id(&expr_rctx.run_id)
                .options(PlatformOptions::Container {
                    docker_url: docker_url.as_deref(),
                    image,
                    volumes,
                });
        }

        RunsOn::Build {
            name,
            tag,
            dockerfile,
            docker_url,
            volumes: _,
        } => {
            builder = builder
                .platform_id(&expr_rctx.run_id)
                .options(PlatformOptions::Container {
                    image: Image::build(name, dockerfile, tag),
                    docker_url: docker_url.as_deref(),
                    volumes,
                });
        }

        RunsOn::SshFromGlobalConfig { ssh_config } => {
            let config = config.ssh(ssh_config)?;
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
            builder = builder
                .platform_id(&expr_rctx.run_id)
                .options(PlatformOptions::Ssh(SshConnectOptions::new(
                    &config.host,
                    port,
                    &config.user,
                    auth,
                )));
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
            builder = builder
                .platform_id(&expr_rctx.run_id)
                .options(PlatformOptions::Ssh(SshConnectOptions::new(
                    &config.host,
                    port,
                    &config.user,
                    auth,
                )));
        }
    }

    let platform = builder.build().await?;

    run_ctx.add_platform(platform.clone()).await?;
    Ok(platform)
}

#[cfg(test)]
mod tests {
    use bld_config::BldConfig;
    use bld_core::{
        artifacts::Artifacts,
        context::{Context, local::LocalContextMessage},
        fs::FileSystem,
        logger::Logger,
        platform::Platform,
        regex::RegexCache,
    };
    use bld_pkg::PackageManager;
    use bld_utils::sync::IntoArc;
    use regex::Regex;

    use anyhow::Result;
    use bld_config::{SshConfig, SshUserAuth};
    use std::collections::HashMap;

    use crate::{
        artifacts::v3::DownloadArtifact,
        expr::v3::{
            context::CommonReadonlyRuntimeExprContext,
            parser::EXPR_REGEX,
            traits::{ExprText, ExprValue, OutputScope, WritableRuntimeExprContext},
        },
        external::v3::External,
        job::v3::Job,
        outputs::v3::Output,
        pipeline::v3::Pipeline,
        runner::activity::RunActivity,
        runner::v3::{MockRootState, RootState, State, state::JobState, test_utils::TempDir},
        runs_on::v3::RunsOn,
        scalar::ScalarValue,
        step::v3::{ShellCommand, Step},
        strategy::v3::{FailFastValue, MatrixValue, Strategy},
    };

    use super::{JobRunner, JobRunnerOptions};

    #[test]
    pub fn condition_eval_success() {
        let job_name = "main".to_string();
        let config = BldConfig::default().into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let platform = Platform::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let expr_rctx = CommonReadonlyRuntimeExprContext::default().into_arc();
        let state = JobState::default();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        let pipeline = Pipeline::default().into_arc();

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline,
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };
        let job = JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        };

        assert!(matches!(job.condition(None), Ok(true)));

        assert!(matches!(job.condition(Some("${{ true }}")), Ok(true)));

        assert!(matches!(
            job.condition(Some("${{ \"John\" == \"James\" }}")),
            Ok(false)
        ));

        assert!(job.condition(Some("${{ true == \"James\" }}")).is_err());

        assert!(
            job.condition(Some("hello world ${{ true == \"James\" }}"))
                .is_err()
        );

        assert!(job.condition(Some("${{ true }} == false")).is_err());

        assert!(job.condition(Some("x ${{ true }}")).is_err());

        assert!(matches!(job.condition(Some(" ${{ true }} ")), Ok(true)));
    }

    #[test]
    pub fn condition_eval_accepts_text_true_and_false() {
        let job_name = "main".to_string();
        let config = BldConfig::default().into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let platform = Platform::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let expr_rctx = CommonReadonlyRuntimeExprContext::default().into_arc();
        let state = JobState::default();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        let pipeline = Pipeline::default().into_arc();

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline,
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };
        let job = JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        };

        // A text value of "true" starts the step, mirroring an input whose value is "true".
        assert!(matches!(job.condition(Some("${{ \"true\" }}")), Ok(true)));

        // A text value of "false" skips the step, mirroring an input whose value is "false".
        assert!(matches!(job.condition(Some("${{ \"false\" }}")), Ok(false)));

        // A number is not a valid condition value and must produce an error naming the type.
        let number_err = job.condition(Some("${{ 1 }}")).unwrap_err();
        assert!(number_err.to_string().contains("number"));

        // An array is not a valid condition value and must produce an error.
        assert!(job.condition(Some("${{ [1, 2] }}")).is_err());
    }

    #[test]
    pub fn resolve_working_dir_evaluates_expressions() {
        let job_name = "main".to_string();
        let config = BldConfig::default().into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let platform = Platform::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let inputs: HashMap<String, String> =
            [("worktree_dir".to_string(), "/tmp/some-worktree".to_string())]
                .into_iter()
                .collect();
        let expr_rctx = CommonReadonlyRuntimeExprContext {
            inputs: crate::expr::v3::context::text_inputs(&inputs),
            ..Default::default()
        }
        .into_arc();
        let state = JobState::default();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        let pipeline = Pipeline::default().into_arc();

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline,
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };
        let mut job = JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        };

        // Neither the step nor the job has a value: there is no result.
        assert_eq!(job.resolve_working_dir(&None).unwrap(), None);

        // The step has a value and the job has none: the result is the value of the step.
        assert_eq!(
            job.resolve_working_dir(&Some("${{ inputs.worktree_dir }}".to_string()))
                .unwrap(),
            Some("/tmp/some-worktree".to_string())
        );

        job.working_dir = Some("/job/working/dir".to_string());

        // The step has no value and the job has a value: the result is the value of the job.
        assert_eq!(
            job.resolve_working_dir(&None).unwrap(),
            Some("/job/working/dir".to_string())
        );

        // The step has a value and the job has a value: the result is the value of the step.
        assert_eq!(
            job.resolve_working_dir(&Some("/step/working/dir".to_string()))
                .unwrap(),
            Some("/step/working/dir".to_string())
        );

        // The value of the job holds an expression: the runner evaluates it.
        job.working_dir = Some("${{ inputs.worktree_dir }}".to_string());
        assert_eq!(
            job.resolve_working_dir(&None).unwrap(),
            Some("/tmp/some-worktree".to_string())
        );
    }

    #[test]
    pub fn resolve_artifact_path_joins_the_job_working_dir() {
        let config = BldConfig::default().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name: "main".to_string(),
            logger: Logger::mock().into_arc(),
            config,
            fs,
            run_ctx: Context::mock().into_arc(),
            pipeline: Pipeline::default().into_arc(),
            regex_cache: RegexCache::mock().into_arc(),
            expr_regex: Regex::new(EXPR_REGEX).unwrap().into_arc(),
            expr_rctx: CommonReadonlyRuntimeExprContext::default().into_arc(),
            package_manager,
            artifacts: Artifacts::mock().into_arc(),
            state: JobState::default(),
        };
        let mut job = JobRunner {
            options,
            platform: Some(Platform::mock().into_arc()),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        };

        // Without a job working directory the platform resolves the path.
        assert_eq!(job.resolve_artifact_path("out.txt").unwrap(), "out.txt");

        job.working_dir = Some("/job/dir".to_string());
        assert_eq!(
            job.resolve_artifact_path("dist/out.txt").unwrap(),
            "/job/dir/dist/out.txt"
        );
        assert_eq!(
            job.resolve_artifact_path("/abs/out.txt").unwrap(),
            "/abs/out.txt"
        );

        // A relative job working directory stays relative for the platform to resolve.
        job.working_dir = Some("sub".to_string());
        assert_eq!(job.resolve_artifact_path("out.txt").unwrap(), "sub/out.txt");
    }

    fn job_runner_for_env_test(
        job: &Job,
        expr_rctx: CommonReadonlyRuntimeExprContext,
    ) -> JobRunner<JobState> {
        let job_name = "main".to_string();
        let config = BldConfig::default().into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let platform = Platform::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let state = JobState::default();
        let package_manager = PackageManager::new(config.clone()).into_arc();

        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(job_name.clone(), job.clone());
        let pipeline = pipeline.into_arc();

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline,
            regex_cache,
            expr_regex,
            expr_rctx: expr_rctx.into_arc(),
            package_manager,
            artifacts,
            state,
        };

        JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            outputs: HashMap::new(),
            working_dir: None,
        }
    }

    /// A job's env value is merged into the expr context that builds every command of the
    /// job, so a value declared on the job reaches the text of a shell command the same way
    /// a value declared on the file already does.
    #[test]
    pub fn job_env_value_reaches_command_success() {
        let job = Job {
            env: [("GREETING".to_string(), "hello from job".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        };

        let mut runner = job_runner_for_env_test(&job, CommonReadonlyRuntimeExprContext::default());
        runner.options.expr_rctx =
            JobRunner::<JobState>::extend_expr_rctx(&job, &runner.options).unwrap();

        assert_eq!(
            runner.eval_all_expr("echo ${{ env.GREETING }}").unwrap(),
            "echo hello from job"
        );
    }

    /// The two levels merge in the order file, job: a job value with the same name as a
    /// file value replaces it, so an expression sees the job's value, not the file's.
    #[test]
    pub fn job_env_value_replaces_file_env_with_same_name_success() {
        let job = Job {
            env: [("NAME".to_string(), "job-value".to_string())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let file_env: HashMap<String, String> = [("NAME".to_string(), "file-value".to_string())]
            .into_iter()
            .collect();
        let expr_rctx = CommonReadonlyRuntimeExprContext {
            env: file_env.into_arc(),
            ..Default::default()
        };

        let mut runner = job_runner_for_env_test(&job, expr_rctx);
        runner.options.expr_rctx =
            JobRunner::<JobState>::extend_expr_rctx(&job, &runner.options).unwrap();

        assert_eq!(
            runner.eval_all_expr("${{ env.NAME }}").unwrap(),
            "job-value"
        );
    }

    fn resolve_runs_on(runs_on: RunsOn, inputs: Vec<(&str, &str)>) -> Result<RunsOn> {
        let job_name = "main".to_string();
        let config = BldConfig::default().into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();

        let inputs: HashMap<String, String> = inputs
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let expr_rctx = CommonReadonlyRuntimeExprContext {
            inputs: crate::expr::v3::context::text_inputs(&inputs),
            ..Default::default()
        }
        .into_arc();

        let state = JobState::default();
        let package_manager = PackageManager::new(config.clone()).into_arc();

        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            job_name.clone(),
            Job {
                runs_on,
                ..Default::default()
            },
        );
        let pipeline = pipeline.into_arc();
        let job = pipeline.jobs.get(&job_name).unwrap().clone();

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline,
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };

        JobRunner::resolve_runs_on(&job, &options)
    }

    #[test]
    pub fn resolve_runs_on_evaluates_container_image_expr_success() {
        let resolved = resolve_runs_on(
            RunsOn::ContainerOrMachine("${{ inputs.image }}".to_string()),
            vec![("image", "ubuntu:22.04")],
        )
        .unwrap();

        assert!(resolved.volumes().is_empty());
        match resolved {
            RunsOn::ContainerOrMachine(image) => assert_eq!(image, "ubuntu:22.04"),
            other => panic!("expected ContainerOrMachine, got {other:?}"),
        }
    }

    #[test]
    pub fn resolve_runs_on_evaluates_pull_fields_and_volumes_expr_success() {
        let resolved = resolve_runs_on(
            RunsOn::Pull {
                image: "${{ inputs.image }}".to_string(),
                registry: None,
                pull: Some(true),
                docker_url: None,
                volumes: vec!["${{ inputs.worktree_dir }}:${{ inputs.worktree_dir }}".to_string()],
            },
            vec![
                ("image", "my-registry/my-image:latest"),
                ("worktree_dir", "/home/user/worktree"),
            ],
        )
        .unwrap();

        assert_eq!(
            resolved.volumes(),
            ["/home/user/worktree:/home/user/worktree".to_string()]
        );
        match resolved {
            RunsOn::Pull { image, .. } => assert_eq!(image, "my-registry/my-image:latest"),
            other => panic!("expected Pull, got {other:?}"),
        }
    }

    #[test]
    pub fn resolve_runs_on_evaluates_build_and_ssh_fields_expr_success() {
        let resolved = resolve_runs_on(
            RunsOn::Build {
                name: "${{ inputs.name }}".to_string(),
                tag: "${{ inputs.tag }}".to_string(),
                dockerfile: "${{ inputs.dir }}/Dockerfile".to_string(),
                docker_url: None,
                volumes: vec![],
            },
            vec![
                ("name", "my-image"),
                ("tag", "1.0.0"),
                ("dir", "/home/user"),
            ],
        )
        .unwrap();

        match resolved {
            RunsOn::Build {
                name,
                tag,
                dockerfile,
                ..
            } => {
                assert_eq!(name, "my-image");
                assert_eq!(tag, "1.0.0");
                assert_eq!(dockerfile, "/home/user/Dockerfile");
            }
            other => panic!("expected Build, got {other:?}"),
        }

        let resolved = resolve_runs_on(
            RunsOn::Ssh(SshConfig {
                host: "${{ inputs.host }}".to_string(),
                port: "2222".to_string(),
                user: "${{ inputs.user }}".to_string(),
                userauth: SshUserAuth::Password {
                    password: "${{ inputs.password }}".to_string(),
                },
            }),
            vec![
                ("host", "localhost"),
                ("user", "some_user"),
                ("password", "some_password"),
            ],
        )
        .unwrap();

        match resolved {
            RunsOn::Ssh(config) => {
                assert_eq!(config.host, "localhost");
                assert_eq!(config.user, "some_user");
                assert!(
                    matches!(config.userauth, SshUserAuth::Password { password } if password == "some_password")
                );
            }
            other => panic!("expected Ssh, got {other:?}"),
        }
    }

    #[test]
    pub fn resolve_runs_on_with_runtime_expr_failure() {
        let data = vec![
            RunsOn::ContainerOrMachine("${{ steps.build.outputs.image }}".to_string()),
            RunsOn::ContainerOrMachine("${{ matrix.image }}".to_string()),
            RunsOn::Pull {
                image: "ubuntu:22.04".to_string(),
                registry: None,
                pull: Some(true),
                docker_url: None,
                volumes: vec!["${{ matrix.dir }}:/work".to_string()],
            },
        ];

        for runs_on in data {
            let result = resolve_runs_on(runs_on, vec![]);
            assert!(result.is_err(), "expected an error for runtime expression");
        }
    }

    #[tokio::test]
    pub async fn run_state_management_success() {
        // Arrange
        let data: Vec<String> = (0..10).map(|x| format!("step-{x}")).collect();
        let job_name = "test".to_string();
        let logger = Logger::mock().into_arc();
        let config = BldConfig::default().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let mut pipeline = Pipeline::default();
        let platform = Platform::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let expr_rctx = CommonReadonlyRuntimeExprContext::default().into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        let mut state = MockRootState::new();

        let mut steps = vec![];

        state.expect_get_exec_id().returning(|| Some("test"));

        state
            .expect_update_state()
            .withf(|state| matches!(state, State::Running))
            .return_once(|_| ());

        state.expect_set_matrix().returning(|_| ());

        for node_id in &data {
            let node_id_arg = node_id.clone();
            state
                .expect_update_node_state()
                .withf(move |node_id, state| {
                    node_id == node_id_arg && matches!(state, State::Running)
                })
                .return_once(|_, _| ());

            state.expect_set_outputs().returning_st(|_, _| Ok(()));

            let node_id_arg = node_id.clone();
            state
                .expect_update_node_state()
                .withf(move |node_id, state| {
                    node_id == node_id_arg && matches!(state, State::Completed)
                })
                .return_once(|_, _| ());

            steps.push(Step::ComplexSh(Box::new(ShellCommand {
                id: node_id.to_string(),
                run: "echo hello".to_string(),
                ..Default::default()
            })));
        }

        state
            .expect_update_state()
            .withf(|state| matches!(state, State::Completed))
            .return_once(|_| ());

        pipeline.jobs.insert(
            job_name.clone(),
            Job {
                steps,
                ..Default::default()
            },
        );

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            run_ctx,
            pipeline: pipeline.into_arc(),
            logger,
            config,
            fs,
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };
        let runner = JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        };

        // Act
        runner.run().await.unwrap();
    }

    #[tokio::test]
    pub async fn job_level_matrix_expansion_runs_all_combinations_success() {
        let job_name = "main".to_string();
        let config = BldConfig::default().into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let platform = Platform::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let expr_rctx = CommonReadonlyRuntimeExprContext::default().into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        let mut state = JobState::new(&job_name);
        state.add_node("build");

        let mut matrix = HashMap::new();
        matrix.insert(
            "os".to_string(),
            MatrixValue::Array(vec![
                ScalarValue::Text("linux".to_string()),
                ScalarValue::Text("windows".to_string()),
            ]),
        );
        matrix.insert(
            "version".to_string(),
            MatrixValue::Array(vec![
                ScalarValue::Text("v2".to_string()),
                ScalarValue::Text("v3".to_string()),
            ]),
        );

        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            job_name.clone(),
            Job {
                strategy: Some(Strategy {
                    matrix,
                    fail_fast: None,
                }),
                steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                    id: "build".to_string(),
                    run: "echo ${{ matrix.os }} ${{ matrix.version }}".to_string(),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        );

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline: pipeline.into_arc(),
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };
        let runner = JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        };

        let result = runner.run().await;
        assert!(result.is_ok(), "error: {:?}", result.err());
    }

    #[tokio::test]
    pub async fn step_level_matrix_expansion_runs_all_combinations_success() {
        let job_name = "main".to_string();
        let config = BldConfig::default().into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let platform = Platform::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let expr_rctx = CommonReadonlyRuntimeExprContext::default().into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        let mut state = JobState::new(&job_name);
        state.add_node("build");

        let mut matrix = HashMap::new();
        matrix.insert(
            "os".to_string(),
            MatrixValue::Array(vec![
                ScalarValue::Text("linux".to_string()),
                ScalarValue::Text("windows".to_string()),
            ]),
        );

        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            job_name.clone(),
            Job {
                steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                    id: "build".to_string(),
                    run: "echo ${{ matrix.os }}".to_string(),
                    strategy: Some(Strategy {
                        matrix,
                        fail_fast: None,
                    }),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        );

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline: pipeline.into_arc(),
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };
        let runner = JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        };

        let result = runner.run().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    pub async fn combined_job_and_step_matrix_full_cartesian_success() {
        let job_name = "main".to_string();
        let config = BldConfig::default().into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let platform = Platform::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let expr_rctx = CommonReadonlyRuntimeExprContext::default().into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        let mut state = JobState::new(&job_name);
        state.add_node("build");

        let mut job_matrix = HashMap::new();
        job_matrix.insert(
            "os".to_string(),
            MatrixValue::Array(vec![
                ScalarValue::Text("linux".to_string()),
                ScalarValue::Text("windows".to_string()),
            ]),
        );

        let mut step_matrix = HashMap::new();
        step_matrix.insert(
            "version".to_string(),
            MatrixValue::Array(vec![
                ScalarValue::Text("v2".to_string()),
                ScalarValue::Text("v3".to_string()),
            ]),
        );

        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            job_name.clone(),
            Job {
                strategy: Some(Strategy {
                    matrix: job_matrix,
                    fail_fast: None,
                }),
                steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                    id: "build".to_string(),
                    run: "echo ${{ matrix.os }} ${{ matrix.version }}".to_string(),
                    strategy: Some(Strategy {
                        matrix: step_matrix,
                        fail_fast: None,
                    }),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        );

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline: pipeline.into_arc(),
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };
        let runner = JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        };

        let result = runner.run().await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    pub async fn job_matrix_fail_fast_true_stops_at_first_failure() {
        let job_name = "main".to_string();
        let config = BldConfig::default().into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let platform = Platform::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let expr_rctx = CommonReadonlyRuntimeExprContext::default().into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();

        let mut state = MockRootState::new();
        state.expect_update_state().returning(|_| ());
        state.expect_set_matrix().returning(|_| ());
        state
            .expect_update_node_state()
            .withf(|_, state| matches!(state, State::Failed { .. }))
            .times(1)
            .returning(|_, _| ());

        let mut matrix = HashMap::new();
        matrix.insert(
            "n".to_string(),
            MatrixValue::Array(vec![
                ScalarValue::Text("1".to_string()),
                ScalarValue::Text("2".to_string()),
                ScalarValue::Text("3".to_string()),
            ]),
        );

        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            job_name.clone(),
            Job {
                strategy: Some(Strategy {
                    matrix,
                    fail_fast: None,
                }),
                steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                    id: "build".to_string(),
                    run: "echo hello".to_string(),
                    condition: Some("${{ 1 }} ${{ 2 }}".to_string()),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        );

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline: pipeline.into_arc(),
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };
        let runner = JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        };

        let result = runner.run().await;
        assert!(result.is_err());
    }

    #[tokio::test]
    pub async fn job_matrix_fail_fast_false_runs_all_and_aggregates() {
        let job_name = "main".to_string();
        let config = BldConfig::default().into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let platform = Platform::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let expr_rctx = CommonReadonlyRuntimeExprContext::default().into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();

        let mut state = MockRootState::new();
        state.expect_update_state().returning(|_| ());
        state.expect_set_matrix().returning(|_| ());
        state
            .expect_update_node_state()
            .withf(|_, state| matches!(state, State::Failed { .. }))
            .times(3)
            .returning(|_, _| ());

        let mut matrix = HashMap::new();
        matrix.insert(
            "n".to_string(),
            MatrixValue::Array(vec![
                ScalarValue::Text("1".to_string()),
                ScalarValue::Text("2".to_string()),
                ScalarValue::Text("3".to_string()),
            ]),
        );

        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            job_name.clone(),
            Job {
                strategy: Some(Strategy {
                    matrix,
                    fail_fast: Some(FailFastValue::Bool(false)),
                }),
                steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                    id: "build".to_string(),
                    run: "echo hello".to_string(),
                    condition: Some("${{ 1 }} ${{ 2 }}".to_string()),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        );

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline: pipeline.into_arc(),
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };
        let runner = JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        };

        let result = runner.run().await;
        assert!(result.is_err());
    }

    const ACTION_WITH_OUTPUT: &str = r#"
version: 3
type: action
name: Inner

inputs:
  tag:
    type: text
    required: true

outputs:
  echoed: ${{ inputs.tag }}

steps:
  - id: noop
    run: echo noop
"#;

    fn job_runner_calling_action(dir: &TempDir, step: External) -> JobRunner<JobState> {
        job_runner_calling_action_with_strategy(dir, step, None)
    }

    fn job_runner_calling_action_with_strategy(
        dir: &TempDir,
        step: External,
        strategy: Option<Strategy>,
    ) -> JobRunner<JobState> {
        let job_name = "main".to_string();
        let config = BldConfig {
            root_dir: dir.root_dir(),
            ..Default::default()
        }
        .into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let platform = Platform::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let expr_rctx = CommonReadonlyRuntimeExprContext::default().into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();

        let mut state = JobState::new(&job_name);
        state.add_node(&step.id);

        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            job_name.clone(),
            Job {
                strategy,
                steps: vec![Step::ExternalFile(Box::new(step))],
                ..Default::default()
            },
        );

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline: pipeline.into_arc(),
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };
        JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        }
    }

    #[tokio::test]
    pub async fn download_artifact_step_with_false_condition_is_skipped() {
        let job_name = "main".to_string();
        let config = BldConfig::default().into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let platform = Platform::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let expr_rctx = CommonReadonlyRuntimeExprContext::default().into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        let mut state = JobState::new(&job_name);
        state.add_node("download");

        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            job_name.clone(),
            Job {
                steps: vec![Step::DownloadArtifact(Box::new(DownloadArtifact {
                    id: "download".to_string(),
                    download: "artifact-name".to_string(),
                    to: "some/path".to_string(),
                    condition: Some("${{ false }}".to_string()),
                }))],
                ..Default::default()
            },
        );

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline: pipeline.into_arc(),
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };
        let runner = JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        };

        let result = runner.run().await;
        assert!(result.is_ok(), "error: {:?}", result.err());

        let runner = result.unwrap();
        assert!(matches!(
            runner.options.state.get_node_state("download"),
            Some(State::Default)
        ));
    }

    #[tokio::test]
    pub async fn download_artifact_step_with_true_condition_runs() {
        let job_name = "main".to_string();
        let config = BldConfig::default().into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let platform = Platform::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let expr_rctx = CommonReadonlyRuntimeExprContext::default().into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        let mut state = JobState::new(&job_name);
        state.add_node("download");

        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            job_name.clone(),
            Job {
                steps: vec![Step::DownloadArtifact(Box::new(DownloadArtifact {
                    id: "download".to_string(),
                    download: "artifact-name".to_string(),
                    to: "some/path".to_string(),
                    condition: Some("${{ true }}".to_string()),
                }))],
                ..Default::default()
            },
        );

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline: pipeline.into_arc(),
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };
        let runner = JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        };

        let result = runner.run().await;
        assert!(result.is_ok(), "error: {:?}", result.err());

        let runner = result.unwrap();
        assert!(matches!(
            runner.options.state.get_node_state("download"),
            Some(State::Completed)
        ));
    }

    #[tokio::test]
    pub async fn dispose_platform_runs_after_step_failure() {
        let job_name = "main".to_string();
        let config = BldConfig::default().into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let run_ctx = Context::Local {
            tx,
            token: Default::default(),
        }
        .into_arc();
        let platform = Platform::mock().into_arc();
        let platform_id = platform.id().to_string();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let expr_rctx = CommonReadonlyRuntimeExprContext::default().into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        let mut state = JobState::new(&job_name);
        state.add_node("build");

        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            job_name.clone(),
            Job {
                dispose: true,
                steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                    id: "build".to_string(),
                    run: "echo hello".to_string(),
                    // More than one expression in a condition is rejected, so the step
                    // errors out without needing to run any real shell command.
                    condition: Some("${{ 1 }} ${{ 2 }}".to_string()),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        );

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline: pipeline.into_arc(),
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };
        let runner = JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        };

        let result = runner.run().await;
        assert!(result.is_err(), "expected the failing step to error out");

        let message = rx
            .try_recv()
            .expect("expected the platform to be removed from the run context");
        assert!(
            matches!(message, LocalContextMessage::RemovePlatform(id) if id == platform_id),
            "expected a RemovePlatform message for the job's platform"
        );
    }

    #[tokio::test]
    pub async fn condition_false_job_never_builds_a_platform() {
        let job_name = "main".to_string();
        let config = BldConfig::default().into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let run_ctx = Context::Local {
            tx,
            token: Default::default(),
        }
        .into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let expr_rctx = CommonReadonlyRuntimeExprContext::default().into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        let mut state = JobState::new(&job_name);
        state.add_node("s");

        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            job_name.clone(),
            Job {
                condition: Some("${{ false }}".to_string()),
                steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                    id: "s".to_string(),
                    run: "echo not run".to_string(),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        );

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline: pipeline.into_arc(),
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };

        let runner = JobRunner::new(options).await.unwrap();
        let runner = runner.run().await.unwrap();

        assert!(
            runner.platform.is_none(),
            "expected a skipped job to never build a platform"
        );
        assert!(runner.is_skipped().is_some());
        assert!(
            rx.try_recv().is_err(),
            "expected no platform to be registered with the run context"
        );
    }

    #[actix_web::test]
    pub async fn job_step_calling_action_stores_its_outputs_success() {
        let dir = TempDir::new("job_step_calling_action_stores_its_outputs");
        dir.write("inner.yaml", ACTION_WITH_OUTPUT);

        let mut with = HashMap::new();
        with.insert(
            "tag".to_string(),
            ScalarValue::Text("my-image:latest".to_string()),
        );

        let runner = job_runner_calling_action(
            &dir,
            External {
                id: "call_action".to_string(),
                uses: "inner.yaml".to_string(),
                with,
                ..Default::default()
            },
        );

        let result = runner.run().await;
        assert!(result.is_ok(), "error: {:?}", result.err());

        let runner = result.unwrap();
        let output = runner
            .options
            .state
            .get_output(OutputScope::Step, "call_action", "echoed");
        assert_eq!(
            output.unwrap(),
            ExprValue::Text(ExprText::Owned("my-image:latest".to_string()))
        );
    }

    async fn single_matrix_value_output(dir_name: &str, value: MatrixValue) -> String {
        let dir = TempDir::new(dir_name);
        dir.write("inner.yaml", ACTION_WITH_OUTPUT);

        let mut with = HashMap::new();
        with.insert(
            "tag".to_string(),
            ScalarValue::Text("${{ matrix.tag }}".to_string()),
        );

        let mut matrix = HashMap::new();
        matrix.insert("tag".to_string(), value);

        let runner = job_runner_calling_action_with_strategy(
            &dir,
            External {
                id: "call_action".to_string(),
                uses: "inner.yaml".to_string(),
                with,
                ..Default::default()
            },
            Some(Strategy {
                matrix,
                fail_fast: None,
            }),
        );

        let result = runner.run().await;
        assert!(result.is_ok(), "error: {:?}", result.err());

        result
            .unwrap()
            .options
            .state
            .get_output(OutputScope::Step, "call_action", "echoed")
            .unwrap()
            .to_string()
    }

    #[actix_web::test]
    pub async fn job_step_with_number_matrix_value_success() {
        let output = single_matrix_value_output(
            "job_step_with_number_matrix_value",
            MatrixValue::Array(vec![ScalarValue::Number(1.0)]),
        )
        .await;
        assert_eq!(output, "1");
    }

    #[actix_web::test]
    pub async fn job_step_with_expr_number_matrix_value_is_typed_success() {
        let output = single_matrix_value_output(
            "job_step_with_expr_number_matrix_value_is_typed",
            MatrixValue::Expr("${{ [3.10] }}".to_string()),
        )
        .await;
        assert_eq!(output, "3.1");
    }

    #[actix_web::test]
    pub async fn job_step_with_strategy_calling_action_stores_no_outputs_success() {
        let dir = TempDir::new("job_step_with_strategy_calling_action_stores_no_outputs");
        dir.write("inner.yaml", ACTION_WITH_OUTPUT);

        let mut with = HashMap::new();
        with.insert(
            "tag".to_string(),
            ScalarValue::Text("${{ matrix.tag }}".to_string()),
        );

        let mut matrix = HashMap::new();
        matrix.insert(
            "tag".to_string(),
            MatrixValue::Array(vec![
                ScalarValue::Text("one".to_string()),
                ScalarValue::Text("two".to_string()),
            ]),
        );

        let runner = job_runner_calling_action(
            &dir,
            External {
                id: "call_action".to_string(),
                uses: "inner.yaml".to_string(),
                with,
                strategy: Some(Strategy {
                    matrix,
                    fail_fast: None,
                }),
                ..Default::default()
            },
        );

        let result = runner.run().await;
        assert!(result.is_ok(), "error: {:?}", result.err());

        // Each combination produces a different map, so none is stored and reading one
        // back gives an error instead of the value of a single combination.
        let runner = result.unwrap();
        assert!(
            runner
                .options
                .state
                .get_output(OutputScope::Step, "call_action", "echoed")
                .is_err()
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn job_runner_with_outputs(
        dir: &TempDir,
        job_name: &str,
        step: External,
        job_outputs: HashMap<String, Output>,
        needs: Option<crate::job::v3::Needs>,
        incoming_job_outputs: HashMap<String, HashMap<String, String>>,
    ) -> JobRunner<JobState> {
        let config = BldConfig {
            root_dir: dir.root_dir(),
            ..Default::default()
        }
        .into_arc();
        let logger = Logger::mock().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let platform = Platform::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let expr_rctx = CommonReadonlyRuntimeExprContext::default().into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();

        let mut state = JobState::new(job_name);
        state.add_node(&step.id);
        state.set_job_outputs(incoming_job_outputs).unwrap();

        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            job_name.to_string(),
            Job {
                needs,
                steps: vec![Step::ExternalFile(Box::new(step))],
                outputs: job_outputs,
                ..Default::default()
            },
        );

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name: job_name.to_string(),
            logger,
            config,
            fs,
            run_ctx,
            pipeline: pipeline.into_arc(),
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };
        JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        }
    }

    /// Two jobs, the second in the needs of the first: the second job's own `outputs` key
    /// reads a value produced by the first job through `jobs.<name>.outputs.<name>`, and the
    /// value it resolves is exactly the one the first job produced.
    #[actix_web::test]
    pub async fn job_reads_output_of_a_job_listed_in_its_needs_success() {
        let dir = TempDir::new("job_reads_output_of_a_job_listed_in_its_needs");
        dir.write("inner.yaml", ACTION_WITH_OUTPUT);

        let mut with = HashMap::new();
        with.insert(
            "tag".to_string(),
            ScalarValue::Text("my-image:latest".to_string()),
        );

        let mut build_outputs = HashMap::new();
        build_outputs.insert(
            "version".to_string(),
            Output::Simple("${{ steps.call_action.outputs.echoed }}".to_string()),
        );

        let build = job_runner_with_outputs(
            &dir,
            "build",
            External {
                id: "call_action".to_string(),
                uses: "inner.yaml".to_string(),
                with,
                ..Default::default()
            },
            build_outputs,
            None,
            HashMap::new(),
        );

        let build = build.run().await.unwrap();
        assert_eq!(
            build.outputs.get("version").map(String::as_str),
            Some("my-image:latest")
        );

        let mut incoming = HashMap::new();
        incoming.insert("build".to_string(), build.outputs.clone());

        let mut publish_outputs = HashMap::new();
        publish_outputs.insert(
            "got".to_string(),
            Output::Simple("${{ jobs.build.outputs.version }}".to_string()),
        );

        let publish = job_runner_with_outputs(
            &dir,
            "publish",
            External {
                id: "call_action".to_string(),
                uses: "inner.yaml".to_string(),
                with: {
                    let mut with = HashMap::new();
                    with.insert(
                        "tag".to_string(),
                        ScalarValue::Text("unrelated".to_string()),
                    );
                    with
                },
                ..Default::default()
            },
            publish_outputs,
            Some(crate::job::v3::Needs::Single("build".to_string())),
            incoming,
        );

        let publish = publish.run().await.unwrap();
        assert_eq!(
            publish.outputs.get("got").map(String::as_str),
            Some("my-image:latest")
        );
    }

    /// A job that never runs because its condition fails still resolves to an empty map of
    /// outputs, and a job that reads one of its values gets a clear error rather than a
    /// stale or default value.
    #[actix_web::test]
    pub async fn job_reading_output_of_a_skipped_job_fails_clearly() {
        let dir = TempDir::new("job_reading_output_of_a_skipped_job");
        dir.write("inner.yaml", ACTION_WITH_OUTPUT);

        let mut incoming = HashMap::new();
        // Mirrors what the pipeline runner stores for a job that was skipped: present in
        // the map, but with no outputs of its own.
        incoming.insert("build".to_string(), HashMap::new());

        let mut publish_outputs = HashMap::new();
        publish_outputs.insert(
            "got".to_string(),
            Output::Simple("${{ jobs.build.outputs.version }}".to_string()),
        );

        let mut with = HashMap::new();
        with.insert(
            "tag".to_string(),
            ScalarValue::Text("unrelated".to_string()),
        );

        let publish = job_runner_with_outputs(
            &dir,
            "publish",
            External {
                id: "call_action".to_string(),
                uses: "inner.yaml".to_string(),
                with,
                ..Default::default()
            },
            publish_outputs,
            Some(crate::job::v3::Needs::Single("build".to_string())),
            incoming,
        );

        let result = publish.run().await;
        let error = result.err().expect("expected an error").to_string();
        assert!(
            error.contains("version") && error.contains("build"),
            "{error}"
        );
    }

    fn job_runner_with_named_step(step: Step, strategy: Option<Strategy>) -> JobRunner<JobState> {
        let job_name = "main".to_string();
        let config = BldConfig::default().into_arc();
        let logger = Logger::in_memory().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let run_ctx = Context::mock().into_arc();
        let platform = Platform::mock().into_arc();
        let artifacts = Artifacts::mock().into_arc();
        let regex_cache = RegexCache::mock().into_arc();
        let expr_regex = Regex::new(EXPR_REGEX).unwrap().into_arc();
        let expr_rctx = CommonReadonlyRuntimeExprContext::default().into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        let mut state = JobState::new(&job_name);
        state.add_node(step.id());

        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            job_name.clone(),
            Job {
                strategy,
                steps: vec![step],
                ..Default::default()
            },
        );

        let options = JobRunnerOptions {
            activity: RunActivity::mock(),
            job_name,
            logger,
            config,
            fs,
            run_ctx,
            pipeline: pipeline.into_arc(),
            regex_cache,
            expr_regex,
            expr_rctx,
            package_manager,
            artifacts,
            state,
        };
        JobRunner {
            options,
            platform: Some(platform),
            runs_on: RunsOn::default(),
            working_dir: None,
            outputs: HashMap::new(),
        }
    }

    #[actix_web::test]
    pub async fn step_name_with_matrix_value_is_evaluated_success() {
        let mut matrix = HashMap::new();
        matrix.insert(
            "os".to_string(),
            MatrixValue::Array(vec![
                ScalarValue::Text("linux".to_string()),
                ScalarValue::Text("mac".to_string()),
            ]),
        );

        let runner = job_runner_with_named_step(
            Step::ComplexSh(Box::new(ShellCommand {
                id: "build".to_string(),
                name: Some("Build for ${{ matrix.os }}".to_string()),
                run: "echo build".to_string(),
                ..Default::default()
            })),
            Some(Strategy {
                matrix,
                fail_fast: None,
            }),
        );
        let logger = runner.options.logger.clone();

        let result = runner.run().await;
        assert!(result.is_ok(), "error: {:?}", result.err());

        let output = logger.try_retrieve_output().await.unwrap();
        assert!(output.contains("Build for linux"), "{output}");
        assert!(output.contains("Build for mac"), "{output}");
        assert!(!output.contains("${{"), "{output}");
    }

    #[actix_web::test]
    pub async fn step_name_with_invalid_expression_fails_the_step() {
        let runner = job_runner_with_named_step(
            Step::ComplexSh(Box::new(ShellCommand {
                id: "build".to_string(),
                name: Some("Build for ${{ matrix.os }}".to_string()),
                run: "echo build".to_string(),
                ..Default::default()
            })),
            None,
        );

        let result = runner.run().await;
        assert!(result.is_err());
    }

    #[actix_web::test]
    pub async fn external_step_name_is_evaluated_success() {
        let dir = TempDir::new("external_step_name_is_evaluated");
        dir.write("inner.yaml", ACTION_WITH_OUTPUT);

        let mut with = HashMap::new();
        with.insert(
            "tag".to_string(),
            ScalarValue::Text("static-tag".to_string()),
        );

        let mut runner = job_runner_calling_action(
            &dir,
            External {
                id: "call_action".to_string(),
                name: Some("Call ${{ \"inner\" }}".to_string()),
                uses: "inner.yaml".to_string(),
                with,
                ..Default::default()
            },
        );
        let logger = Logger::in_memory().into_arc();
        runner.options.logger = logger.clone();

        let result = runner.run().await;
        assert!(result.is_ok(), "error: {:?}", result.err());

        let output = logger.try_retrieve_output().await.unwrap();
        assert!(output.contains("Call inner"), "{output}");
    }

    #[actix_web::test]
    pub async fn external_step_uses_is_evaluated_success() {
        let dir = TempDir::new("external_step_uses_is_evaluated");
        dir.write("inner.yaml", ACTION_WITH_OUTPUT);

        let mut with = HashMap::new();
        with.insert(
            "tag".to_string(),
            ScalarValue::Text("static-tag".to_string()),
        );

        let runner = job_runner_calling_action(
            &dir,
            External {
                id: "call_action".to_string(),
                uses: "${{ \"inner\" }}.yaml".to_string(),
                with,
                ..Default::default()
            },
        );

        let result = runner.run().await;
        assert!(result.is_ok(), "error: {:?}", result.err());

        let runner = result.unwrap();
        let output = runner
            .options
            .state
            .get_output(OutputScope::Step, "call_action", "echoed");
        assert_eq!(
            output.unwrap(),
            ExprValue::Text(ExprText::Owned("static-tag".to_string()))
        );
    }
}
