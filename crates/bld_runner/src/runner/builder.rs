use anyhow::{Result, anyhow, bail};
use bld_config::BldConfig;
use bld_core::{
    artifacts::{Artifacts, ArtifactsStore},
    context::Context,
    fs::FileSystem,
    logger::Logger,
    platform::{
        Image, Platform,
        builder::{PlatformBuilder, PlatformOptions},
    },
    regex::RegexCache,
    signals::UnixSignalsBackend,
};
use bld_models::dtos::{SupervisorMessages, WorkerMessages};
use bld_pkg::PackageManager;
use bld_utils::sync::IntoArc;
use chrono::Utc;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::mpsc::{Receiver, Sender};
use tracing::debug;
use uuid::Uuid;

use crate::{
    Dag,
    expr::{
        self,
        v3::context::{CommonReadonlyRuntimeExprContextOptions, expr_rctx},
    },
    files::{
        v3::RunnerFile,
        versioned::{VersionedFile, VersionedFileLoader},
    },
    runner::{self, activity::RunActivity, v3::FileRunner, versioned::VersionedRunner},
    token_context,
};

pub struct RunnerBuilder<'a> {
    run_id: String,
    run_start_time: String,
    config: Option<Arc<BldConfig>>,
    signals: Option<UnixSignalsBackend>,
    logger: Arc<Logger>,
    regex_cache: Arc<RegexCache>,
    fs: Arc<FileSystem>,
    file: Option<&'a str>,
    ipc: Arc<Option<Sender<WorkerMessages>>>,
    supervisor_replies: Option<Receiver<SupervisorMessages>>,
    activity: Option<Arc<RunActivity>>,
    env: Option<Arc<HashMap<String, String>>>,
    inputs: Option<Arc<HashMap<String, String>>>,
    context: Option<Arc<Context>>,
    platform: Option<Arc<Platform>>,
    package_manager: Option<Arc<PackageManager>>,
    artifacts_store: Option<ArtifactsStore>,
    artifacts: Option<Arc<Artifacts>>,
    working_dir: Option<String>,
    is_child: bool,
}

impl Default for RunnerBuilder<'_> {
    fn default() -> Self {
        Self {
            run_id: Uuid::new_v4().to_string(),
            run_start_time: Utc::now().naive_utc().format("%F %X").to_string(),
            config: None,
            signals: None,
            logger: Logger::default().into_arc(),
            regex_cache: RegexCache::default().into_arc(),
            fs: FileSystem::default().into_arc(),
            file: None,
            ipc: None.into_arc(),
            supervisor_replies: None,
            activity: None,
            env: None,
            inputs: None,
            context: None,
            platform: None,
            package_manager: None,
            artifacts_store: None,
            artifacts: None,
            working_dir: None,
            is_child: false,
        }
    }
}

impl<'a> RunnerBuilder<'a> {
    pub fn run_id(mut self, id: &str) -> Self {
        self.run_id = String::from(id);
        self
    }

    pub fn run_start_time(mut self, time: &str) -> Self {
        self.run_start_time = String::from(time);
        self
    }

    pub fn config(mut self, config: Arc<BldConfig>) -> Self {
        self.config = Some(config);
        self
    }

    pub fn signals(mut self, signals: UnixSignalsBackend) -> Self {
        self.signals = Some(signals);
        self
    }

    pub fn logger(mut self, logger: Arc<Logger>) -> Self {
        self.logger = logger;
        self
    }

    pub fn regex_cache(mut self, regex_cache: Arc<RegexCache>) -> Self {
        self.regex_cache = regex_cache;
        self
    }

    pub fn file(mut self, instance: &'a str) -> Self {
        self.file = Some(instance);
        self
    }

    pub fn fs(mut self, fs: Arc<FileSystem>) -> Self {
        self.fs = fs;
        self
    }

    pub fn ipc(mut self, sender: Arc<Option<Sender<WorkerMessages>>>) -> Self {
        self.ipc = sender;
        self
    }

    pub fn supervisor_replies(mut self, replies: Receiver<SupervisorMessages>) -> Self {
        self.supervisor_replies = Some(replies);
        self
    }

    /// The activity of the run that a child file belongs to.
    pub(crate) fn activity(mut self, activity: Arc<RunActivity>) -> Self {
        self.activity = Some(activity);
        self
    }

    pub fn env(mut self, env: Arc<HashMap<String, String>>) -> Self {
        self.env = Some(env);
        self
    }

    pub fn inputs(mut self, inputs: Arc<HashMap<String, String>>) -> Self {
        self.inputs = Some(inputs);
        self
    }

    pub fn context(mut self, context: Arc<Context>) -> Self {
        self.context = Some(context);
        self
    }

    pub fn platform(mut self, platform: Arc<Platform>) -> Self {
        self.platform = Some(platform);
        self
    }

    pub fn package_manager(mut self, package_manager: Arc<PackageManager>) -> Self {
        self.package_manager = Some(package_manager);
        self
    }

    pub fn artifacts_store(mut self, artifacts_store: ArtifactsStore) -> Self {
        self.artifacts_store = Some(artifacts_store);
        self
    }

    pub fn artifacts(mut self, artifacts: Arc<Artifacts>) -> Self {
        self.artifacts = Some(artifacts);
        self
    }

    pub fn working_dir(mut self, working_dir: Option<String>) -> Self {
        self.working_dir = working_dir;
        self
    }

    pub fn is_child(mut self, is_child: bool) -> Self {
        self.is_child = is_child;
        self
    }

    pub async fn build(self) -> Result<VersionedRunner> {
        let config = self
            .config
            .ok_or_else(|| anyhow!("no bld config instance provided"))?;

        let package_manager = self
            .package_manager
            .ok_or_else(|| anyhow!("no bld package manager provided"))?;

        let file = self.file.ok_or_else(|| anyhow!("no pipeline provided"))?;

        debug!("loading file");
        let loader = VersionedFileLoader::new(package_manager.as_ref(), self.fs.as_ref(), false);
        let metadata = loader.load(file).await?;
        metadata
            .file
            .validate(config.clone(), self.fs.clone(), package_manager.clone())
            .await?;
        VersionedFile::check_dependency_cycles(&config, &self.fs, &package_manager, file).await?;

        let env = self
            .env
            .ok_or_else(|| anyhow!("no env instance provided"))?;

        let inputs = self
            .inputs
            .ok_or_else(|| anyhow!("no inputs instance provided"))?;

        if let Some(required_inputs) = metadata.file.required_inputs() {
            let missing = missing_required_inputs(required_inputs, &inputs);
            if !missing.is_empty() {
                bail!("missing required inputs: {}", missing.join(", "));
            }
        }

        let context = self
            .context
            .ok_or_else(|| anyhow!("no context instance provided"))?;

        let artifacts = self
            .artifacts
            .or_else(|| {
                self.artifacts_store
                    .map(|x| Artifacts::new(config.clone(), &self.run_id, x).into_arc())
            })
            .ok_or_else(|| anyhow!("no artifacts or artifacts store was provided"))?;

        let activity = self.activity.unwrap_or_else(|| {
            RunActivity::new(
                &self.run_id,
                context.clone(),
                self.ipc.clone(),
                self.supervisor_replies,
            )
            .into_arc()
        });

        let runner = match metadata.file {
            VersionedFile::Version1(pipeline) => {
                let options = match pipeline.runs_on.as_str() {
                    "machine" => PlatformOptions::Machine,
                    image => PlatformOptions::Container {
                        image: Image::Use(image),
                        docker_url: None,
                        volumes: Vec::new(),
                    },
                };

                let conn = context.get_conn();
                let platform = PlatformBuilder::default()
                    .platform_id(&self.run_id)
                    .options(options)
                    .config(config.clone())
                    .pipeline_env(&pipeline.environment)
                    .env(env.clone())
                    .logger(self.logger.clone())
                    .conn(conn)
                    .build()
                    .await?;

                context.add_platform(platform.clone()).await?;

                VersionedRunner::V1(Box::new(runner::v1::Runner {
                    run_id: self.run_id,
                    run_start_time: self.run_start_time,
                    config,
                    signals: self.signals,
                    logger: self.logger,
                    fs: self.fs,
                    pipeline,
                    ipc: self.ipc,
                    activity,
                    env,
                    vars: inputs,
                    context,
                    platform,
                    package_manager,
                    artifacts,
                    is_child: self.is_child,
                    has_faulted: false,
                }))
            }

            VersionedFile::Version2(mut pipeline) => {
                let pipeline_context = token_context::v2::PipelineContextBuilder::default()
                    .root_dir(&config.root_dir)
                    .project_dir(&config.project_dir)
                    .add_variables(&pipeline.variables)
                    .add_variables(&inputs)
                    .add_environment(&pipeline.environment)
                    .add_environment(&env)
                    .run_id(&self.run_id)
                    .run_start_time(&self.run_start_time)
                    .regex_cache(self.regex_cache.clone())
                    .build()?;

                pipeline.apply_tokens(&pipeline_context).await?;

                VersionedRunner::V2(Box::new(runner::v2::Runner {
                    run_id: self.run_id,
                    run_start_time: self.run_start_time,
                    config,
                    signals: self.signals,
                    logger: self.logger,
                    regex_cache: self.regex_cache,
                    fs: self.fs,
                    pipeline: pipeline.into_arc(),
                    ipc: self.ipc,
                    activity,
                    env,
                    context,
                    platform: None,
                    package_manager,
                    artifacts,
                    is_child: self.is_child,
                    has_faulted: false,
                }))
            }

            VersionedFile::Version3(RunnerFile::PipelineFileType(pipeline)) => {
                let mut dag: Dag = pipeline.as_ref().try_into()?;
                dag.reduce_edges();

                let pipeline = (*pipeline).into_arc();

                let expr_rctx = expr_rctx(CommonReadonlyRuntimeExprContextOptions {
                    obj: pipeline.as_ref(),
                    config: config.clone(),
                    inputs,
                    declared_inputs: &pipeline.inputs,
                    env,
                    declared_env: &pipeline.env,
                    run_id: self.run_id,
                    run_start_time: self.run_start_time,
                })?
                .into_arc();

                let expr_regex = Regex::new(expr::v3::parser::EXPR_REGEX)?.into_arc();

                let runner = Box::new(runner::v3::PipelineRunner {
                    config,
                    expr_regex,
                    expr_rctx,
                    pipeline,
                    dag,
                    run_ctx: context,
                    fs: self.fs.clone(),
                    regex_cache: self.regex_cache.clone(),
                    signals: self.signals,
                    logger: self.logger,
                    package_manager,
                    artifacts,
                    ipc: self.ipc,
                    activity,
                    is_child: self.is_child,
                    has_faulted: false,
                });
                VersionedRunner::V3(FileRunner::Pipeline(runner))
            }

            VersionedFile::Version3(RunnerFile::ActionFileType(action)) => {
                if !self.is_child {
                    bail!("cannot run action files");
                }

                let expr_regex = Regex::new(expr::v3::parser::EXPR_REGEX)?;

                let expr_rctx = expr_rctx(CommonReadonlyRuntimeExprContextOptions {
                    obj: action.as_ref(),
                    config: config.clone(),
                    inputs,
                    declared_inputs: &action.inputs,
                    env,
                    declared_env: &HashMap::new(),
                    run_id: self.run_id,
                    run_start_time: self.run_start_time,
                })?;

                let platform = self
                    .platform
                    .ok_or_else(|| anyhow!("no platform provided"))?;

                let runner = Box::new(runner::v3::ActionRunner::<runner::v3::ActionState>::new(
                    self.logger,
                    *action,
                    platform,
                    artifacts,
                    expr_regex,
                    expr_rctx,
                    config,
                    self.fs,
                    context,
                    self.regex_cache,
                    package_manager,
                    self.working_dir,
                    activity,
                ));
                VersionedRunner::V3(FileRunner::Action(runner))
            }
        };

        Ok(runner)
    }
}

fn missing_required_inputs<'a>(
    required: HashSet<&'a str>,
    supplied: &HashMap<String, String>,
) -> Vec<&'a str> {
    let mut missing: Vec<&str> = required
        .into_iter()
        .filter(|name| !supplied.contains_key(*name))
        .collect();
    missing.sort_unstable();
    missing
}

#[cfg(test)]
mod tests {
    use super::missing_required_inputs;
    use std::collections::{HashMap, HashSet};

    #[test]
    pub fn missing_required_inputs_reports_input_without_supplied_value() {
        let required = HashSet::from(["target"]);
        let supplied = HashMap::new();

        assert_eq!(missing_required_inputs(required, &supplied), vec!["target"]);
    }

    #[test]
    pub fn missing_required_inputs_is_empty_when_input_is_supplied() {
        let required = HashSet::from(["target"]);
        let mut supplied = HashMap::new();
        supplied.insert("target".to_string(), "production".to_string());

        assert!(missing_required_inputs(required, &supplied).is_empty());
    }

    #[test]
    pub fn missing_required_inputs_reports_only_the_unsupplied_ones() {
        let required = HashSet::from(["target", "region"]);
        let mut supplied = HashMap::new();
        supplied.insert("target".to_string(), "production".to_string());

        assert_eq!(missing_required_inputs(required, &supplied), vec!["region"]);
    }
}
