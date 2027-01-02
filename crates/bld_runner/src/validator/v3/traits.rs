use std::{collections::HashMap, sync::Arc};

use anyhow::Result;
use bld_config::BldConfig;
use bld_core::fs::FileSystem;
use bld_pkg::PackageManager;

use crate::expr::v3::traits::ExprType;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExprScope {
    StartOfRun,
    Runtime,
}

pub trait ValidatorContext<'a> {
    fn get_config(&self) -> Arc<BldConfig>;
    fn get_fs(&self) -> Arc<FileSystem>;
    fn get_package_manager(&self) -> Arc<PackageManager>;
    fn push_section(&mut self, section: &'a str);
    fn push_job_section(&mut self, section: &'a str);
    fn pop_section(&mut self);
    #[allow(dead_code)]
    fn clear_section(&mut self);
    fn append_error(&mut self, error: &str);
    fn expression_count(&self, value: &str) -> usize;
    fn contains_expressions(&mut self, value: &str) -> bool;
    fn validate_expressions(&mut self, symbol: &'a str, scope: ExprScope);
    fn validate_array_expression(&mut self, symbol: &'a str, scope: ExprScope) -> Option<ExprType>;
    fn validate_typed_expression(&mut self, symbol: &'a str, scope: ExprScope, expected: &ExprType);
    fn set_matrix_type(&mut self, key: &str, ty: Option<ExprType>);
    fn remove_matrix_type(&mut self, key: &str);
    fn matrix_refs(&self, value: &str) -> Vec<String>;
    fn step_output_refs(&self, value: &str) -> Vec<String>;
    fn job_output_refs(&self, value: &str) -> Vec<String>;
    fn validate_file_path(&mut self, value: &'a str);
    fn validate_env(&mut self, env: &'a HashMap<String, String>, scope: ExprScope);
    fn validate_condition(&mut self, condition: &'a str, scope: ExprScope);
}

pub trait ConsumeValidator {
    async fn validate(self) -> Result<()>;
}

pub trait Validate<'a> {
    async fn validate<C: ValidatorContext<'a>>(&'a self, ctx: &mut C);
}
