use crate::{
    inputs::v3::{Input, input_default_text},
    job::v3::Job,
    traits::{IntoVariables, Variables},
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[cfg(feature = "all")]
use {
    crate::{
        deps::v3::{Dependencies, Dependency},
        expr::v3::{
            context::{env_resolution_order, out_of_scope},
            parser::Rule,
            traits::{
                EvalObject, ExprText, ExprValue, OutputScope, ReadonlyRuntimeExprContext,
                WritableRuntimeExprContext,
            },
        },
        inputs::v3::validate_inputs,
        validator::v3::{ExprScope, Validate, ValidatorContext},
    },
    anyhow::{Result, bail},
    bld_config::definitions::{
        KEYWORD_BLD_DIR_V3, KEYWORD_PROJECT_DIR_V3, KEYWORD_RUN_PROPS_ID_V3,
        KEYWORD_RUN_PROPS_START_TIME_V3,
    },
    bld_core::fs::FileSystem,
    bld_pkg::PackageManager,
    cron::Schedule,
    pest::iterators::Pairs,
    std::{iter::Peekable, str::FromStr},
    tracing::debug,
};

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct Pipeline {
    pub name: Option<String>,

    pub cron: Option<String>,

    #[serde(default)]
    pub env: HashMap<String, String>,

    #[serde(default)]
    pub inputs: HashMap<String, Input>,

    #[serde(default)]
    pub jobs: HashMap<String, Job>,
}

impl Pipeline {
    pub fn inputs_map(&self) -> HashMap<String, String> {
        self.inputs
            .iter()
            .map(|(name, input)| (name.to_owned(), input_default_text(input)))
            .collect()
    }

    pub fn required_inputs(&self) -> Option<HashSet<&str>> {
        if !self.inputs.is_empty() {
            let inputs = self
                .inputs
                .iter()
                .filter(|(_, v)| v.is_required() && v.default_value().is_none())
                .map(|(k, _)| k.as_str())
                .collect();
            Some(inputs)
        } else {
            None
        }
    }

    #[cfg(feature = "all")]
    fn validate_cron<'a, C: ValidatorContext<'a>>(&'a self, ctx: &mut C) {
        let Some(cron) = self.cron.as_ref() else {
            return;
        };
        ctx.push_section("cron");
        if ctx.contains_expressions(cron) {
            ctx.validate_expressions(cron, ExprScope::StartOfRun);
        } else if let Err(e) = Schedule::from_str(cron) {
            let error = format!("{cron} {e}");
            ctx.append_error(&error);
        }
        ctx.pop_section();
    }

    #[cfg(feature = "all")]
    async fn validate_jobs<'a, C: ValidatorContext<'a>>(&'a self, ctx: &mut C) {
        ctx.push_section("jobs");

        if self.jobs.is_empty() {
            ctx.append_error("Pipeline must have at least one job defined");
        }

        let mut job_ids = HashSet::new();
        let mut needs_defined = true;
        for (name, job) in &self.jobs {
            ctx.push_job_section(name);
            debug!("Validating {name} job's steps");
            let job_id = &job.id;
            if !job_ids.insert(job_id) {
                ctx.push_section(job_id);
                ctx.append_error(&format!("Duplicate job id '{job_id}' found"));
                ctx.pop_section();
            }

            debug!("Validating {name} job's needs section");
            ctx.push_section("needs");
            for need in job.needs_iter() {
                if !self.jobs.contains_key(need) {
                    needs_defined = false;
                    ctx.append_error(&format!("job depends on undefined job '{need}'"));
                }
            }
            ctx.pop_section();

            job.validate(ctx).await;
            ctx.pop_section();
        }

        if needs_defined {
            debug!("Validating pipeline's jobs dependency graph for cycles");
            if let Err(e) = crate::dag::Dag::try_from(self) {
                ctx.append_error(&e.to_string());
            }
        }

        ctx.pop_section();
    }
}

impl IntoVariables for Pipeline {
    fn into_variables(self) -> Variables {
        let mut inputs: Option<HashMap<String, String>> = None;

        if !self.inputs.is_empty() {
            let map = self
                .inputs
                .into_iter()
                .map(|(name, input)| {
                    let default = input_default_text(&input);
                    (name, default)
                })
                .collect();
            inputs = Some(map);
        }

        (inputs, Some(self.env))
    }
}

#[cfg(feature = "all")]
impl<'a> Dependencies<'a> for Pipeline {
    async fn local_deps(&'a self, fs: &FileSystem) -> Vec<Dependency<'a>> {
        let mut dependecies = vec![];
        for job in self.jobs.values() {
            dependecies.append(&mut job.local_deps(fs).await);
        }
        dependecies
    }

    async fn remote_deps(&'a self, manager: &PackageManager) -> Vec<Dependency<'a>> {
        let mut dependecies = vec![];
        for job in self.jobs.values() {
            dependecies.append(&mut job.remote_deps(manager).await);
        }
        dependecies
    }

    async fn jobs(&'a self) -> Vec<Dependency<'a>> {
        let mut set = HashSet::new();
        for name in self.jobs.keys() {
            set.insert(name.as_str());
        }
        set.into_iter().map(Dependency::Job).collect()
    }

    async fn all(&'a self, manager: &PackageManager, fs: &FileSystem) -> Vec<Dependency<'a>> {
        let mut deps = self.local_deps(fs).await;
        deps.append(&mut self.remote_deps(manager).await);
        deps
    }
}

#[cfg(feature = "all")]
impl<'a> EvalObject<'a> for Pipeline {
    fn eval_object<RCtx: ReadonlyRuntimeExprContext<'a>, WCtx: WritableRuntimeExprContext>(
        &'a self,
        path: &mut Peekable<Pairs<'a, Rule>>,
        rctx: &'a RCtx,
        wctx: &'a WCtx,
    ) -> Result<ExprValue<'a>> {
        let Some(object) = path.next() else {
            bail!("no object path present");
        };

        let object_path = object.as_span().as_str();
        let mut object_parts = object.into_inner().peekable();
        let Some(part) = object_parts.peek() else {
            bail!("expected at least one part in the object path");
        };

        match part.as_span().as_str() {
            "name" => {
                let name = self.name.as_ref().map_or("", |x| x.as_str());
                Ok(ExprValue::Text(ExprText::Ref(name)))
            }

            "cron" => {
                let cron = self.cron.as_ref().map_or("", |x| x.as_str());
                Ok(ExprValue::Text(ExprText::Ref(cron)))
            }

            "inputs" => {
                let Some(part) = object_parts.nth(1) else {
                    bail!("expected name of input in object path");
                };
                let name = part.as_span().as_str();
                rctx.get_input(name)
            }

            "env" => {
                let Some(part) = object_parts.nth(1) else {
                    bail!("expected name of env variable in object path");
                };
                let name = part.as_span().as_str();
                rctx.get_env(name)
            }

            // Keywords section
            value if value == KEYWORD_BLD_DIR_V3 => {
                Ok(ExprValue::Text(ExprText::Ref(rctx.get_root_dir())))
            }

            value if value == KEYWORD_PROJECT_DIR_V3 => {
                Ok(ExprValue::Text(ExprText::Ref(rctx.get_project_dir())))
            }

            value if value == KEYWORD_RUN_PROPS_ID_V3 => {
                Ok(ExprValue::Text(ExprText::Ref(rctx.get_run_id())))
            }

            value if value == KEYWORD_RUN_PROPS_START_TIME_V3 => {
                Ok(ExprValue::Text(ExprText::Ref(rctx.get_run_start_time())))
            }

            "jobs" => {
                let Some(job_name) = object_parts.nth(1) else {
                    bail!("expected name of job in object path");
                };
                let job_name = job_name.as_span().as_str();

                let Some(part) = object_parts.next() else {
                    bail!("expected 'outputs' in jobs object path");
                };
                if part.as_span().as_str() != "outputs" {
                    bail!("invalid jobs field: {}", part.as_span().as_str());
                }

                let Some(part) = object_parts.next() else {
                    bail!("expected name of output in object path");
                };
                let name = part.as_span().as_str();

                wctx.get_output(OutputScope::Job, job_name, name)
            }

            // Move evaluation to the job level
            _ => {
                let Some(exec_id) = wctx.get_exec_id() else {
                    return Err(out_of_scope(object_path));
                };
                let Some(job) = self.jobs.get(exec_id) else {
                    bail!("unable to find executing job id");
                };
                job.eval_object(&mut object_parts, rctx, wctx)
            }
        }
    }
}

#[cfg(feature = "all")]
impl<'a> Validate<'a> for Pipeline {
    async fn validate<C: ValidatorContext<'a>>(&'a self, ctx: &mut C) {
        debug!("Validating pipeline");

        if let Some(name) = self.name.as_ref() {
            debug!("Validating pipeline's name value");
            ctx.push_section("name");
            ctx.validate_expressions(name, ExprScope::StartOfRun);
            ctx.pop_section();
        }

        debug!("Validating pipeline's cron value");
        self.validate_cron(ctx);

        debug!("Validating pipeline's inputs section");
        validate_inputs(&self.inputs, ctx).await;

        debug!("Validating pipeline's env section");
        ctx.push_section("env");
        ctx.validate_env(&self.env, ExprScope::StartOfRun);
        if let Err(e) = env_resolution_order(&self.env, &HashMap::new()) {
            ctx.append_error(&e.to_string());
        }
        ctx.pop_section();

        debug!("Validating pipeline's jobs section");
        self.validate_jobs(ctx).await;
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::Arc};

    use bld_config::BldConfig;
    use bld_core::fs::FileSystem;
    use bld_pkg::PackageManager;
    use bld_utils::sync::IntoArc;

    use crate::{
        expr::v3::{
            context::CommonReadonlyRuntimeExprContext,
            exec::CommonExprExecutor,
            traits::{
                EvalExpr, ExprText, ExprType, ExprValue, MockWritableRuntimeExprContext,
                OutputScope,
            },
        },
        external::v3::External,
        inputs::v3::{Input, InputValue},
        job::v3::{Job, Needs},
        scalar::{ScalarType, ScalarValue},
        step::v3::{ShellCommand, Step},
        validator::v3::{ExprScope, RunnerFileValidator, Validate, ValidatorContext},
    };
    use crate::{files::v3::RunnerFile, validator::v3::ConsumeValidator};

    use super::Pipeline;

    struct RecordingValidatorContext {
        errors: Vec<String>,
        config: Arc<BldConfig>,
        fs: Arc<FileSystem>,
        package_manager: Arc<PackageManager>,
    }

    impl RecordingValidatorContext {
        fn new() -> Self {
            let config = BldConfig::default().into_arc();
            Self {
                errors: Vec::new(),
                fs: FileSystem::local(config.clone()).into_arc(),
                package_manager: PackageManager::new(config.clone()).into_arc(),
                config,
            }
        }
    }

    impl<'a> ValidatorContext<'a> for RecordingValidatorContext {
        fn get_config(&self) -> Arc<BldConfig> {
            self.config.clone()
        }

        fn get_fs(&self) -> Arc<FileSystem> {
            self.fs.clone()
        }

        fn get_package_manager(&self) -> Arc<PackageManager> {
            self.package_manager.clone()
        }

        fn push_section(&mut self, _section: &'a str) {}

        fn push_job_section(&mut self, _section: &'a str) {}

        fn pop_section(&mut self) {}

        fn clear_section(&mut self) {}

        fn append_error(&mut self, error: &str) {
            self.errors.push(error.to_string());
        }

        fn expression_count(&self, _value: &str) -> usize {
            0
        }

        fn contains_expressions(&mut self, _value: &str) -> bool {
            false
        }

        fn validate_expressions(&mut self, _symbol: &'a str, _scope: ExprScope) {}

        fn validate_file_path(&mut self, _value: &'a str) {}

        fn validate_env(&mut self, _env: &'a HashMap<String, String>, _scope: ExprScope) {}

        fn validate_array_expression(
            &mut self,
            _symbol: &'a str,
            _scope: ExprScope,
        ) -> Option<ExprType> {
            None
        }

        fn validate_typed_expression(
            &mut self,
            _symbol: &'a str,
            _scope: ExprScope,
            _expected: &ExprType,
        ) {
        }

        fn set_matrix_type(&mut self, _key: &str, _ty: Option<ExprType>) {}

        fn remove_matrix_type(&mut self, _key: &str) {}

        fn validate_condition(&mut self, _condition: &'a str, _scope: ExprScope) {}

        fn step_output_refs(&self, _value: &str) -> Vec<String> {
            vec![]
        }

        fn matrix_refs(&self, _value: &str) -> Vec<String> {
            vec![]
        }

        fn job_output_refs(&self, _value: &str) -> Vec<String> {
            vec![]
        }
    }

    fn job_with_needs(needs: Option<Needs>) -> Job {
        Job {
            needs,
            steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                run: "echo hello".to_string(),
                ..Default::default()
            }))],
            ..Default::default()
        }
    }

    fn complex_input(default: &str) -> Input {
        Input::text(default)
    }

    fn with_single_job(mut pipeline: Pipeline) -> Pipeline {
        if !pipeline.jobs.is_empty() {
            return pipeline;
        }
        pipeline.jobs.insert(
            "main".to_string(),
            Job {
                steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                    id: "build".to_string(),
                    run: "echo hello".to_string(),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        );
        pipeline
    }

    async fn validate_pipeline(pipeline: Pipeline) -> anyhow::Result<()> {
        let config = BldConfig::default().into_arc();
        let file_system = FileSystem::local(config.clone()).into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        let file = RunnerFile::PipelineFileType(Box::new(with_single_job(pipeline)));

        RunnerFileValidator::new(&file, config, file_system, package_manager)
            .validate()
            .await
    }

    #[tokio::test]
    pub async fn start_of_run_values_validation_success() {
        let mut pipeline = Pipeline::default();
        pipeline.inputs.insert(
            "worktree_root".to_string(),
            complex_input("${{ bld_project_dir }}/../worktrees"),
        );
        pipeline.env.insert(
            "LOGS".to_string(),
            "${{ inputs.worktree_root }}/logs".to_string(),
        );

        let result = validate_pipeline(pipeline).await;
        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    /// A required input has no value until a run supplies one, so validation stands in an
    /// empty value rather than reporting every use of it as an error.
    #[tokio::test]
    pub async fn required_input_without_default_validation_success() {
        let mut pipeline = Pipeline::default();
        pipeline.inputs.insert(
            "worktree_dir".to_string(),
            Input {
                required: true,
                ..Input::typed(ScalarType::Text, None)
            },
        );
        pipeline.jobs.insert(
            "main".to_string(),
            Job {
                steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                    id: "build".to_string(),
                    run: "echo ${{ inputs.worktree_dir }}".to_string(),
                    working_dir: Some("${{ inputs.worktree_dir }}".to_string()),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        );

        let result = validate_pipeline(pipeline).await;
        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    #[tokio::test]
    pub async fn condition_that_uses_an_input_validation_success() {
        let mut pipeline = Pipeline::default();
        pipeline.inputs.insert(
            "flag".to_string(),
            Input::typed(
                ScalarType::Boolean,
                Some(InputValue::Scalar(ScalarValue::Boolean(true))),
            ),
        );
        pipeline.jobs.insert(
            "main".to_string(),
            Job {
                condition: Some("${{ inputs.flag }}".to_string()),
                steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                    id: "a".to_string(),
                    run: "echo A RAN".to_string(),
                    condition: Some("${{ inputs.flag }}".to_string()),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        );

        let result = validate_pipeline(pipeline).await;
        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    #[tokio::test]
    pub async fn external_uses_and_server_expressions_validation_success() {
        let mut pipeline = Pipeline::default();
        pipeline
            .inputs
            .insert("target".to_string(), complex_input("inner.yaml"));
        pipeline
            .inputs
            .insert("server".to_string(), complex_input("remote"));
        pipeline.jobs.insert(
            "main".to_string(),
            Job {
                steps: vec![
                    Step::ExternalFile(Box::new(External {
                        id: "local".to_string(),
                        uses: "${{ inputs.target }}".to_string(),
                        ..Default::default()
                    })),
                    Step::ExternalFile(Box::new(External {
                        id: "remote".to_string(),
                        uses: "${{ inputs.target }}".to_string(),
                        server: Some("${{ inputs.server }}".to_string()),
                        ..Default::default()
                    })),
                ],
                ..Default::default()
            },
        );

        let result = validate_pipeline(pipeline).await;
        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    /// Neither the value of an input nor the value of a step output is known during
    /// validation, so an index into either one can only be checked by the run itself.
    #[tokio::test]
    pub async fn index_into_input_and_step_output_validation_success() {
        let mut pipeline = Pipeline::default();
        pipeline.inputs.insert(
            "list".to_string(),
            Input::typed(
                ScalarType::Array,
                Some(InputValue::Array(vec![
                    ScalarValue::Text("a".to_string()),
                    ScalarValue::Text("b".to_string()),
                ])),
            ),
        );
        pipeline.jobs.insert(
            "main".to_string(),
            Job {
                steps: vec![
                    Step::ComplexSh(Box::new(ShellCommand {
                        id: "build".to_string(),
                        run: r#"echo 'items=["x", "y"]' >> $BLD_OUTPUTS"#.to_string(),
                        ..Default::default()
                    })),
                    Step::ComplexSh(Box::new(ShellCommand {
                        id: "show".to_string(),
                        run: r#"echo "${{ inputs.list[0] }} ${{ steps.build.outputs.items[0] }}""#
                            .to_string(),
                        ..Default::default()
                    })),
                ],
                ..Default::default()
            },
        );

        let result = validate_pipeline(pipeline).await;
        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    #[tokio::test]
    pub async fn runtime_expr_in_input_default_and_env_validation_failure() {
        let mut pipeline = Pipeline::default();
        pipeline.inputs.insert(
            "image".to_string(),
            complex_input("${{ steps.build.outputs.image }}"),
        );
        pipeline
            .env
            .insert("OS".to_string(), "${{ matrix.os }}".to_string());

        let Err(e) = validate_pipeline(pipeline).await else {
            panic!("expected a validation error for runtime expressions");
        };
        let error = e.to_string();
        assert!(
            error.contains(
                "[inputs > image > default] 'steps.build.outputs.image' is not available at the start of a run"
            ),
            "{error}"
        );
        assert!(
            error.contains("[env > OS] 'matrix.os' is not available at the start of a run"),
            "{error}"
        );
    }

    /// A value declared on a job is available to the expressions of that job, so a step
    /// that reads one passes validation even when the file declares no such value.
    #[tokio::test]
    pub async fn job_env_value_used_by_expression_of_same_job_validation_success() {
        let mut pipeline = Pipeline::default();
        pipeline
            .env
            .insert("LOG_LEVEL".to_string(), "info".to_string());
        pipeline.jobs.insert(
            "build".to_string(),
            Job {
                env: [("RUSTFLAGS".to_string(), "-D warnings".to_string())]
                    .into_iter()
                    .collect(),
                steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                    id: "build".to_string(),
                    run: "echo ${{ env.RUSTFLAGS }} ${{ env.LOG_LEVEL }}".to_string(),
                    condition: Some("${{ env.RUSTFLAGS }}".to_string()),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        );

        let result = validate_pipeline(pipeline).await;
        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    /// The values of a job are resolved in one step, before any of them exists, so one
    /// value of a job cannot read another value of the same job.
    #[tokio::test]
    pub async fn job_env_value_reading_another_value_of_the_same_job_validation_failure() {
        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            "build".to_string(),
            Job {
                env: [
                    ("LEVEL".to_string(), "info".to_string()),
                    ("LOG".to_string(), "${{ env.LEVEL }}".to_string()),
                ]
                .into_iter()
                .collect(),
                steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                    id: "build".to_string(),
                    run: "echo hello".to_string(),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        );

        let Err(e) = validate_pipeline(pipeline).await else {
            panic!("expected a validation error for a value that reads a value of its own job");
        };
        let error = e.to_string();
        assert!(error.contains("env variable 'LEVEL' not found"), "{error}");
    }

    #[tokio::test]
    pub async fn env_value_reading_another_env_value_validation_success() {
        let mut pipeline = Pipeline::default();
        pipeline.env.insert("A".to_string(), "a".to_string());
        pipeline
            .env
            .insert("B".to_string(), "${{ env.A }}/b".to_string());

        let result = validate_pipeline(pipeline).await;
        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    #[tokio::test]
    pub async fn env_values_reading_each_other_validation_failure() {
        let mut pipeline = Pipeline::default();
        pipeline
            .env
            .insert("A".to_string(), "${{ env.B }}".to_string());
        pipeline
            .env
            .insert("B".to_string(), "${{ env.A }}".to_string());

        let Err(e) = validate_pipeline(pipeline).await else {
            panic!("expected a validation error for env values that read each other");
        };
        let error = e.to_string();
        assert!(
            error.contains(
                "[env] env variables reference each other in a cycle: env.A -> env.B -> env.A"
            ),
            "{error}"
        );
    }

    /// The values of one job never reach another job, so an expression that reads the env
    /// of a different job is an error.
    #[tokio::test]
    pub async fn env_value_of_another_job_validation_failure() {
        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            "build".to_string(),
            Job {
                env: [("RUSTFLAGS".to_string(), "-D warnings".to_string())]
                    .into_iter()
                    .collect(),
                steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                    id: "build".to_string(),
                    run: "echo hello".to_string(),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        );
        pipeline.jobs.insert(
            "docs".to_string(),
            Job {
                steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                    id: "docs".to_string(),
                    run: "echo ${{ env.RUSTFLAGS }}".to_string(),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        );

        let Err(e) = validate_pipeline(pipeline).await else {
            panic!("expected a validation error for the env of another job");
        };
        let error = e.to_string();
        assert!(
            error.contains("env variable 'RUSTFLAGS' not found"),
            "{error}"
        );
    }

    /// An input that is not declared must be named as an input, not as an env
    /// variable.
    #[tokio::test]
    pub async fn undeclared_input_validation_failure() {
        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            "main".to_string(),
            Job {
                steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                    id: "show".to_string(),
                    run: "echo ${{ inputs.nope }}".to_string(),
                    ..Default::default()
                }))],
                ..Default::default()
            },
        );

        let Err(e) = validate_pipeline(pipeline).await else {
            panic!("expected a validation error for an undeclared input");
        };
        let error = e.to_string();
        assert!(error.contains("input 'nope' not found"), "{error}");
    }

    #[test]
    pub fn name_expr_eval_success() {
        let wctx = MockWritableRuntimeExprContext::new();
        let rctx = CommonReadonlyRuntimeExprContext::default();
        let mut pipeline = Pipeline::default();
        let data = vec![Some("test"), Some("hello world"), Some(""), None];

        for entry in data {
            pipeline.name = entry.map(|x| x.to_string());

            let exec = CommonExprExecutor::new(&pipeline, &rctx, &wctx);
            let Ok(value) = exec.eval("${{ name }}") else {
                panic!("result is an error during expression evaluation");
            };

            let expected = entry
                .map(|x| ExprValue::Text(ExprText::Ref(x)))
                .unwrap_or_else(|| ExprValue::Text(ExprText::Ref("")));

            assert!(matches!(
                value.try_eq(&expected),
                Ok(ExprValue::Boolean(true))
            ));
        }
    }

    #[test]
    pub fn cron_expr_eval_success() {
        let wctx = MockWritableRuntimeExprContext::new();
        let rctx = CommonReadonlyRuntimeExprContext::default();
        let mut pipeline = Pipeline::default();
        let data = vec![
            Some("30 * * * * 1"),
            Some("H 5 * * 1"),
            Some("1 M * * * 2"),
            None,
        ];

        for entry in data {
            pipeline.cron = entry.map(|x| x.to_string());

            let exec = CommonExprExecutor::new(&pipeline, &rctx, &wctx);
            let Ok(value) = exec.eval("${{ cron }}") else {
                panic!("result is an error during expression evaluation");
            };

            let expected = entry
                .map(|x| ExprValue::Text(ExprText::Ref(x)))
                .unwrap_or_else(|| ExprValue::Text(ExprText::Ref("")));

            assert!(matches!(
                value.try_eq(&expected),
                Ok(ExprValue::Boolean(true))
            ));
        }
    }

    #[test]
    pub fn jobs_output_expr_eval_success() {
        let mut wctx = MockWritableRuntimeExprContext::new();
        let rctx = CommonReadonlyRuntimeExprContext::default();
        let pipeline = Pipeline::default();

        wctx.expect_get_output()
            .with(
                mockall::predicate::eq(OutputScope::Job),
                mockall::predicate::eq("build"),
                mockall::predicate::eq("version"),
            )
            .returning(|_, _, _| Ok(ExprValue::Text(ExprText::Ref("1.2.3"))));

        let exec = CommonExprExecutor::new(&pipeline, &rctx, &wctx);
        let actual = exec.eval("${{ jobs.build.outputs.version }}").unwrap();
        assert!(matches!(
            actual.try_eq(&ExprValue::Text(ExprText::Ref("1.2.3"))),
            Ok(ExprValue::Boolean(true))
        ));
    }

    #[test]
    pub fn matrix_expr_eval_success() {
        let mut wctx = MockWritableRuntimeExprContext::new();
        let rctx = CommonReadonlyRuntimeExprContext::default();
        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert("test".to_string(), Job::default());

        wctx.expect_get_exec_id().returning(|| Some("test"));

        wctx.expect_get_matrix_value()
            .with(mockall::predicate::eq("os"))
            .returning(|_| Ok(ExprValue::Text(ExprText::Owned("linux".to_string()))));

        let exec = CommonExprExecutor::new(&pipeline, &rctx, &wctx);
        let actual = exec.eval("${{ matrix.os }}").unwrap();
        assert!(matches!(
            actual.try_eq(&ExprValue::Text(ExprText::Ref("linux"))),
            Ok(ExprValue::Boolean(true))
        ));
    }

    #[test]
    pub fn matrix_undefined_expr_eval_failure() {
        let mut wctx = MockWritableRuntimeExprContext::new();
        let rctx = CommonReadonlyRuntimeExprContext::default();
        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert("test".to_string(), Job::default());

        wctx.expect_get_exec_id().returning(|| Some("test"));

        wctx.expect_get_matrix_value()
            .with(mockall::predicate::eq("missing"))
            .returning(|name| Err(anyhow::anyhow!("matrix value '{name}' not found")));

        let exec = CommonExprExecutor::new(&pipeline, &rctx, &wctx);
        assert!(exec.eval("${{ matrix.missing }}").is_err());
    }

    #[test]
    pub fn inputs_use_rctx_expr_eval_success() {
        // Arrange
        let data: HashMap<String, String> = vec![
            ("name", "john"),
            ("surname", "doe"),
            ("age", "30"),
            ("address", "some address"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

        let wctx = MockWritableRuntimeExprContext::new();
        let rctx = CommonReadonlyRuntimeExprContext {
            inputs: crate::expr::v3::context::text_inputs(&data),
            ..Default::default()
        };
        let pipeline = Pipeline::default();
        let exec = CommonExprExecutor::new(&pipeline, &rctx, &wctx);

        for (name, expected) in data {
            let expr = format!("{} inputs.{name} {}", "${{", "}}");
            // Act
            let actual = exec.eval(&expr).unwrap();

            // Assert
            assert!(matches!(
                actual.try_eq(&ExprValue::Text(ExprText::Ref(&expected))),
                Ok(ExprValue::Boolean(true))
            ));
        }
    }

    #[test]
    pub fn env_use_rctx_expr_eval_success() {
        // Arrange
        let data: HashMap<String, String> = vec![
            ("name", "john"),
            ("surname", "doe"),
            ("age", "30"),
            ("address", "some address"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();

        let wctx = MockWritableRuntimeExprContext::new();
        let rctx = CommonReadonlyRuntimeExprContext {
            env: data.clone().into_arc(),
            ..Default::default()
        };
        let pipeline = Pipeline::default();
        let exec = CommonExprExecutor::new(&pipeline, &rctx, &wctx);

        for (name, expected) in data {
            let expr = format!("{} env.{name} {}", "${{", "}}");
            // Act
            let actual = exec.eval(&expr).unwrap();

            // Assert
            assert!(matches!(
                actual.try_eq(&ExprValue::Text(ExprText::Ref(&expected))),
                Ok(ExprValue::Boolean(true))
            ));
        }
    }

    #[tokio::test]
    pub async fn validate_rejects_job_depending_on_undefined_job() {
        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            "b".to_string(),
            job_with_needs(Some(Needs::Single("missing".to_string()))),
        );

        let mut ctx = RecordingValidatorContext::new();
        pipeline.validate(&mut ctx).await;

        assert!(
            ctx.errors
                .iter()
                .any(|e| e.contains("depends on undefined job") && e.contains("missing")),
            "expected an undefined job dependency error, got: {:?}",
            ctx.errors
        );
    }

    #[tokio::test]
    pub async fn validate_rejects_cyclic_job_dependencies() {
        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            "a".to_string(),
            job_with_needs(Some(Needs::Single("b".to_string()))),
        );
        pipeline.jobs.insert(
            "b".to_string(),
            job_with_needs(Some(Needs::Single("a".to_string()))),
        );

        let mut ctx = RecordingValidatorContext::new();
        pipeline.validate(&mut ctx).await;

        assert!(
            ctx.errors.iter().any(|e| e.contains("cyclic dependency")),
            "expected a cyclic dependency error, got: {:?}",
            ctx.errors
        );
    }

    #[tokio::test]
    pub async fn validate_accepts_valid_job_dependencies() {
        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert("a".to_string(), job_with_needs(None));
        pipeline.jobs.insert(
            "b".to_string(),
            job_with_needs(Some(Needs::Single("a".to_string()))),
        );

        let mut ctx = RecordingValidatorContext::new();
        pipeline.validate(&mut ctx).await;

        assert!(
            !ctx.errors
                .iter()
                .any(|e| e.contains("undefined job") || e.contains("cyclic dependency")),
            "did not expect dependency errors, got: {:?}",
            ctx.errors
        );
    }

    fn job_reading_output_of(name: &str, needs: Option<Needs>) -> Job {
        Job {
            needs,
            steps: vec![Step::ComplexSh(Box::new(ShellCommand {
                run: format!("echo ${{{{ jobs.{name}.outputs.version }}}}"),
                ..Default::default()
            }))],
            ..Default::default()
        }
    }

    fn job_reading_other_job_output(needs: Option<Needs>) -> Job {
        job_reading_output_of("build", needs)
    }

    #[tokio::test]
    pub async fn validate_accepts_job_output_ref_when_job_in_needs() {
        let mut pipeline = Pipeline::default();
        pipeline
            .jobs
            .insert("build".to_string(), job_with_needs(None));
        pipeline.jobs.insert(
            "publish".to_string(),
            job_reading_other_job_output(Some(Needs::Single("build".to_string()))),
        );

        let result = validate_pipeline(pipeline).await;
        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    #[tokio::test]
    pub async fn validate_rejects_job_output_ref_when_job_not_in_needs() {
        let mut pipeline = Pipeline::default();
        pipeline
            .jobs
            .insert("build".to_string(), job_with_needs(None));
        pipeline
            .jobs
            .insert("publish".to_string(), job_reading_other_job_output(None));

        let Err(e) = validate_pipeline(pipeline).await else {
            panic!("expected an error for a job output reference outside of needs");
        };
        let error = e.to_string();
        assert!(
            error.contains("job 'build' is not defined in the needs of job 'publish'"),
            "{error}"
        );
    }

    /// A job name is free to hold any character that an object path allows, so the needs
    /// rule has to hold for a name with a hyphen just as it does for a plain one.
    #[tokio::test]
    pub async fn validate_rejects_job_output_ref_of_hyphenated_job_not_in_needs() {
        let mut pipeline = Pipeline::default();
        pipeline
            .jobs
            .insert("build-image".to_string(), job_with_needs(None));
        pipeline.jobs.insert(
            "publish".to_string(),
            job_reading_output_of("build-image", None),
        );

        let Err(e) = validate_pipeline(pipeline).await else {
            panic!("expected an error for a job output reference outside of needs");
        };
        let error = e.to_string();
        assert!(
            error.contains("job 'build-image' is not defined in the needs of job 'publish'"),
            "{error}"
        );
    }

    fn job_with_output_condition(needs: Option<Needs>) -> Job {
        Job {
            condition: Some("${{ jobs.build.outputs.version == \"1.0\" }}".to_string()),
            ..job_with_needs(needs)
        }
    }

    /// A job's condition is evaluated once the jobs it needs are done, so it can read
    /// their outputs.
    #[tokio::test]
    pub async fn validate_accepts_job_output_ref_in_condition_when_job_in_needs() {
        let mut pipeline = Pipeline::default();
        pipeline
            .jobs
            .insert("build".to_string(), job_with_needs(None));
        pipeline.jobs.insert(
            "publish".to_string(),
            job_with_output_condition(Some(Needs::Single("build".to_string()))),
        );

        let result = validate_pipeline(pipeline).await;
        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    #[tokio::test]
    pub async fn validate_rejects_job_output_ref_in_condition_when_job_not_in_needs() {
        let mut pipeline = Pipeline::default();
        pipeline
            .jobs
            .insert("build".to_string(), job_with_needs(None));
        pipeline
            .jobs
            .insert("publish".to_string(), job_with_output_condition(None));

        let Err(e) = validate_pipeline(pipeline).await else {
            panic!("expected an error for a job output reference outside of needs");
        };
        let error = e.to_string();
        assert!(
            error.contains("job 'build' is not defined in the needs of job 'publish'"),
            "{error}"
        );
    }

    #[test]
    pub fn required_inputs_includes_required_input_without_default() {
        let mut pipeline = Pipeline::default();
        pipeline.inputs.insert(
            "target".to_string(),
            Input {
                required: true,
                ..Input::typed(ScalarType::Text, None)
            },
        );

        let required = pipeline
            .required_inputs()
            .expect("expected required inputs");
        assert!(required.contains("target"));
    }

    #[test]
    pub fn required_inputs_excludes_required_input_with_default() {
        let mut pipeline = Pipeline::default();
        pipeline.inputs.insert(
            "target".to_string(),
            Input {
                required: true,
                ..Input::text("production")
            },
        );

        let required = pipeline
            .required_inputs()
            .expect("expected required inputs");
        assert!(!required.contains("target"));
    }

    #[test]
    pub fn required_inputs_excludes_non_required_input() {
        let mut pipeline = Pipeline::default();
        pipeline
            .inputs
            .insert("target".to_string(), Input::text("staging"));

        let required = pipeline
            .required_inputs()
            .expect("expected required inputs");
        assert!(!required.contains("target"));
    }

    async fn validate_yaml(yaml: &str) -> anyhow::Result<()> {
        let pipeline: Pipeline = serde_yaml_ng::from_str(yaml).unwrap();
        validate_pipeline(pipeline).await
    }

    #[tokio::test]
    pub async fn default_pipeline_template_validation_success() {
        let file: crate::VersionedFile =
            serde_yaml_ng::from_str(bld_config::definitions::DEFAULT_V3_PIPELINE_CONTENT)
                .expect("the default pipeline template must parse");

        let config = BldConfig::default().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        file.validate(config, fs, package_manager).await.unwrap();
    }

    #[tokio::test]
    pub async fn typed_inputs_in_conditions_and_strategy_validation_success() {
        let yaml = r#"
inputs:
  deploy:
    type: boolean
    default: false
  count:
    type: number
    default: 5
  ff:
    type: boolean
    default: true
  oses:
    type: array
    default: [linux, mac]
jobs:
  main:
    runs_on: machine
    if: ${{ inputs.deploy == true && inputs.count > 3 && !inputs.deploy }}
    strategy:
      fail_fast: ${{ inputs.ff }}
      matrix:
        os: ${{ inputs.oses }}
        n: ${{ [1, 2] }}
        flag: [true, false]
    steps:
      - id: s
        run: echo "ok=true" >> $BLD_OUTPUTS
      - if: ${{ steps.s.outputs.ok == true && matrix.n == 1 && matrix.os == 'linux' && matrix.flag }}
        run: echo ${{ matrix.os }}
"#;
        let result = validate_yaml(yaml).await;
        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    #[tokio::test]
    pub async fn mismatched_types_validation_failure() {
        let yaml = r#"
inputs:
  deploy:
    type: text
    default: "false"
  oses:
    type: text
    default: '["linux"]'
jobs:
  main:
    runs_on: machine
    if: ${{ inputs.deploy == true }}
    strategy:
      fail_fast: ${{ inputs.deploy }}
      matrix:
        os: ${{ inputs.oses }}
        n: [a, b]
    steps:
      - id: s
        run: echo ok
        if: ${{ matrix.n == 1 }}
"#;
        let error = validate_yaml(yaml).await.unwrap_err().to_string();
        for expected in [
            "[jobs > main > if] cannot compare text and boolean",
            "[jobs > main > strategy > fail_fast] expected boolean, found text",
            "[jobs > main > strategy > matrix > os] expected an array, found text",
            "cannot compare text and number",
        ] {
            assert!(error.contains(expected), "missing '{expected}' in: {error}");
        }
    }

    #[tokio::test]
    pub async fn step_matrix_types_are_scoped_to_their_step_validation() {
        let yaml = r#"
jobs:
  main:
    runs_on: machine
    steps:
      - id: a
        strategy:
          matrix:
            n: [1, 2]
        if: ${{ matrix.n > 1 }}
        run: echo ${{ matrix.n }}
      - id: b
        strategy:
          matrix:
            n: [a, b]
        if: ${{ matrix.n == 'a' }}
        run: echo ${{ matrix.n }}
"#;
        let result = validate_yaml(yaml).await;
        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    #[tokio::test]
    pub async fn mixed_matrix_list_validation_failure() {
        let yaml = r#"
jobs:
  main:
    runs_on: machine
    strategy:
      matrix:
        os: [linux, 1]
    steps:
      - run: echo ${{ matrix.os }}
"#;
        let error = validate_yaml(yaml).await.unwrap_err().to_string();
        assert!(
            error.contains("Matrix key must contain values of a single type"),
            "{error}"
        );
    }

    #[tokio::test]
    pub async fn input_default_type_validation_failure() {
        let yaml = r#"
inputs:
  count:
    type: number
    default: "5"
  flag:
    type: boolean
    default: [true]
  list:
    type: array
    default: [a, 1]
  expr_count:
    type: number
    default: ${{ bld_project_dir }}
  interpolated:
    type: number
    default: count ${{ 1 }}
"#;
        let error = validate_yaml(yaml).await.unwrap_err().to_string();
        for expected in [
            "[inputs > count > default] default must be of type number, found text",
            "[inputs > flag > default] default must be of type boolean, found array",
            "[inputs > list > default] array default must contain values of a single type",
            "[inputs > expr_count > default] expected number, found text",
            "[inputs > interpolated > default] default of a number input must be a single expression",
        ] {
            assert!(error.contains(expected), "missing '{expected}' in: {error}");
        }
    }

    #[tokio::test]
    pub async fn input_default_expression_of_its_type_validation_success() {
        let yaml = r#"
inputs:
  count:
    type: number
    default: ${{ 5 }}
  list:
    type: array
    default: ${{ ["a", "b"] }}
  root:
    type: text
    default: ${{ bld_project_dir }}/root
"#;
        let result = validate_yaml(yaml).await;
        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    #[tokio::test]
    pub async fn input_default_referencing_another_input_validation_success() {
        let yaml = r#"
inputs:
  first:
    type: text
    default: /root
  second:
    type: text
    default: ${{ inputs.first }}/sub
"#;
        let result = validate_yaml(yaml).await;
        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    #[tokio::test]
    pub async fn cyclic_input_defaults_validation_failure() {
        let yaml = r#"
inputs:
  first:
    type: text
    default: ${{ inputs.second }}
  second:
    type: text
    default: ${{ inputs.first }}/sub
  own:
    type: text
    default: ${{ inputs.own }}
"#;
        let error = validate_yaml(yaml).await.unwrap_err().to_string();
        assert!(
            error.contains(
                "[inputs] input defaults contain a cyclic reference between: first, own, second"
            ),
            "{error}"
        );
    }
}
