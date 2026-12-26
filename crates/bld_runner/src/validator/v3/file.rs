use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use anyhow::Result;
use bld_config::BldConfig;
use bld_core::fs::FileSystem;
use bld_pkg::PackageManager;

use crate::{
    expr::v3::traits::ExprType,
    files::v3::RunnerFile,
    validator::v3::{ValidatorReadonlyRuntimeExprContext, ValidatorWritableRuntimeExprContext},
};

use super::{CommonValidator, ConsumeValidator};

pub struct RunnerFileValidator<'a> {
    file: &'a RunnerFile,
    config: Arc<BldConfig>,
    file_system: Arc<FileSystem>,
    package_manager: Arc<PackageManager>,
}

impl<'a> RunnerFileValidator<'a> {
    pub fn new(
        file: &'a RunnerFile,
        config: Arc<BldConfig>,
        file_system: Arc<FileSystem>,
        package_manager: Arc<PackageManager>,
    ) -> Self {
        Self {
            file,
            config,
            file_system,
            package_manager,
        }
    }
}

impl ConsumeValidator for RunnerFileValidator<'_> {
    async fn validate(self) -> Result<()> {
        match self.file {
            RunnerFile::PipelineFileType(pip) => {
                let inputs: HashMap<String, ExprType> = pip
                    .inputs
                    .iter()
                    .map(|(name, input)| (name.clone(), input.expr_type()))
                    .collect();
                let env: HashSet<String> = pip.env.keys().cloned().collect();
                let expr_rctx = ValidatorReadonlyRuntimeExprContext::new(
                    self.config.clone(),
                    inputs.clone(),
                    env.clone(),
                    String::new(),
                    String::new(),
                );
                // Create expr_rctx for each job's scope
                let job_expr_rctx_values: Vec<(&str, ValidatorReadonlyRuntimeExprContext)> = pip
                    .jobs
                    .iter()
                    .filter(|(_, job)| !job.env.is_empty())
                    .map(|(name, job)| {
                        let mut job_env = env.clone();
                        job_env.extend(job.env.keys().cloned());
                        (
                            name.as_str(),
                            ValidatorReadonlyRuntimeExprContext::new(
                                self.config.clone(),
                                inputs.clone(),
                                job_env,
                                String::new(),
                                String::new(),
                            ),
                        )
                    })
                    .collect();
                let job_expr_rctx: HashMap<&str, &ValidatorReadonlyRuntimeExprContext> =
                    job_expr_rctx_values
                        .iter()
                        .map(|(name, rctx)| (*name, rctx))
                        .collect();
                let expr_wctx: Vec<ValidatorWritableRuntimeExprContext<'_>> = pip
                    .jobs
                    .keys()
                    .map(|k| ValidatorWritableRuntimeExprContext::new(k.as_str()))
                    .collect();
                let job_needs: HashMap<&str, HashSet<&str>> = pip
                    .jobs
                    .iter()
                    .map(|(name, job)| (name.as_str(), job.needs_iter().collect()))
                    .collect();
                CommonValidator::new(
                    pip.as_ref(),
                    self.config,
                    self.file_system,
                    self.package_manager,
                    &expr_rctx,
                    &expr_wctx,
                )?
                .with_job_needs(job_needs)
                .with_job_expr_rctx(job_expr_rctx)
                .validate()
                .await
            }
            RunnerFile::ActionFileType(action) => {
                let expr_rctx = ValidatorReadonlyRuntimeExprContext::new(
                    self.config.clone(),
                    action
                        .inputs
                        .iter()
                        .map(|(name, input)| (name.clone(), input.expr_type()))
                        .collect(),
                    HashSet::new(),
                    String::new(),
                    String::new(),
                )
                .with_any_env();
                let expr_wctx = vec![ValidatorWritableRuntimeExprContext::new("action")];
                CommonValidator::new(
                    action.as_ref(),
                    self.config,
                    self.file_system,
                    self.package_manager,
                    &expr_rctx,
                    &expr_wctx,
                )?
                .validate()
                .await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use bld_config::BldConfig;
    use bld_core::fs::FileSystem;
    use bld_pkg::PackageManager;
    use bld_utils::sync::IntoArc;

    use crate::{
        action::v3::Action,
        files::v3::RunnerFile,
        job::v3::Job,
        pipeline::v3::Pipeline,
        step::v3::{ShellCommand, Step},
        validator::v3::ConsumeValidator,
    };

    use super::RunnerFileValidator;

    fn echo_env_step() -> Step {
        Step::ComplexSh(Box::new(ShellCommand {
            id: "print".to_string(),
            run: "echo ${{ env.X }}".to_string(),
            ..Default::default()
        }))
    }

    async fn validate(file: RunnerFile) -> anyhow::Result<()> {
        let config = BldConfig::default().into_arc();
        let fs = FileSystem::local(config.clone()).into_arc();
        let package_manager = PackageManager::new(config.clone()).into_arc();
        RunnerFileValidator::new(&file, config, fs, package_manager)
            .validate()
            .await
    }

    #[tokio::test]
    async fn action_reading_env_supplied_by_its_caller_passes_validation() {
        let action = Action {
            steps: vec![echo_env_step()],
            ..Default::default()
        };

        let result = validate(RunnerFile::ActionFileType(Box::new(action))).await;

        assert!(result.is_ok(), "unexpected error: {:?}", result.err());
    }

    #[tokio::test]
    async fn pipeline_reading_undeclared_env_fails_validation() {
        let mut pipeline = Pipeline::default();
        pipeline.jobs.insert(
            "job".to_string(),
            Job {
                steps: vec![echo_env_step()],
                ..Default::default()
            },
        );

        let result = validate(RunnerFile::PipelineFileType(Box::new(pipeline))).await;

        assert!(result.is_err());
    }
}
