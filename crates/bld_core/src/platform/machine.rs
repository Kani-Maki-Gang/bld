use crate::logger::Logger;
use anyhow::{Result, anyhow, bail};
use bld_config::{BldConfig, definitions::BLD_OUTPUTS_ENV_VAR_V3, path};
use bld_utils::{shell::get_shell, variables::parse_variables};
use std::{
    collections::HashMap,
    fmt::Write,
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::Arc,
};
use tokio::{
    fs::{copy, create_dir_all, read_dir, read_to_string, remove_dir_all},
    process::Command,
};
use tracing::debug;
use uuid::Uuid;

async fn copy_path(from: &Path, to: &Path) -> Result<()> {
    let metadata = tokio::fs::metadata(from).await?;

    if metadata.is_dir() {
        return copy_dir_recursive(from, to).await;
    }

    let mut to = to.to_path_buf();
    if tokio::fs::metadata(&to)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false)
    {
        let name = from
            .file_name()
            .ok_or_else(|| anyhow!("unable to get the file name of {from:?}"))?;
        to.push(name);
    }

    if let Some(parent) = to.parent() {
        create_dir_all(parent).await?;
    }

    copy(from, &to).await?;
    Ok(())
}

async fn copy_dir_recursive(from: &Path, to: &Path) -> Result<()> {
    create_dir_all(to).await?;

    let mut entries = read_dir(from).await?;
    while let Some(entry) = entries.next_entry().await? {
        let entry_path = entry.path();
        let target_path = to.join(entry.file_name());
        let file_type = entry.file_type().await?;

        if file_type.is_dir() {
            Box::pin(copy_dir_recursive(&entry_path, &target_path)).await?;
        } else {
            copy(&entry_path, &target_path).await?;
        }
    }

    Ok(())
}

pub struct Machine {
    tmp_dir: String,
    env: HashMap<String, String>,
}

impl Machine {
    pub async fn new(
        id: &str,
        config: Arc<BldConfig>,
        pipeline_env: &HashMap<String, String>,
        env: Arc<HashMap<String, String>>,
    ) -> Result<Self> {
        let tmp_path = config.tmp_full_path(id);
        if !tmp_path.is_dir() {
            create_dir_all(&tmp_path).await?;
        }
        Ok(Self {
            tmp_dir: tmp_path.display().to_string(),
            env: Self::create_env(pipeline_env, env),
        })
    }

    fn create_env(
        pipeline_env: &HashMap<String, String>,
        env: Arc<HashMap<String, String>>,
    ) -> HashMap<String, String> {
        let mut map = HashMap::new();

        for (k, v) in pipeline_env.iter() {
            map.insert(k.to_owned(), v.to_owned());
        }

        for (k, v) in env.iter() {
            map.insert(k.to_owned(), v.to_owned());
        }

        map
    }

    fn resolve_path(&self, path: &str) -> String {
        if Path::new(path).is_relative() {
            path![&self.tmp_dir, path].display().to_string()
        } else {
            path.to_string()
        }
    }

    async fn copy(&self, from: &str, to: &str) -> Result<()> {
        copy_path(Path::new(from), Path::new(to)).await
    }

    pub async fn copy_from(&self, from: &str, to: &str) -> Result<()> {
        self.copy(&self.resolve_path(from), to).await
    }

    pub async fn copy_into(&self, from: &str, to: &str) -> Result<()> {
        self.copy(from, &self.resolve_path(to)).await
    }

    pub async fn sh(
        &self,
        logger: Arc<Logger>,
        shell: Option<&str>,
        working_dir: &Option<String>,
        env: Option<&HashMap<String, String>>,
        input: &str,
    ) -> Result<HashMap<String, String>> {
        let id = Uuid::new_v4();
        let outputs_file = path![&self.tmp_dir, id.to_string()];

        let current_dir = self.resolve_path(working_dir.as_ref().unwrap_or(&self.tmp_dir));
        debug!("resolved working directory to {current_dir}");

        let mut shell = match shell {
            Some(shell) => {
                let mut command = Command::new(shell);
                command.args(["-c", input]);
                command
            }
            None => get_shell(&mut vec![input])?,
        };
        shell.kill_on_drop(true);
        shell.envs(&self.env);
        if let Some(env) = env {
            shell.envs(env);
        }
        shell.env(BLD_OUTPUTS_ENV_VAR_V3, &outputs_file);
        shell.current_dir(current_dir);

        let process = shell.output().await?;
        let mut shell_output = String::new();

        if !process.stderr.is_empty() {
            writeln!(shell_output, "{}", String::from_utf8_lossy(&process.stderr))?;
        }

        if !process.stdout.is_empty() {
            writeln!(shell_output, "{}", String::from_utf8_lossy(&process.stdout))?;
        }

        logger.write(shell_output).await?;

        if !ExitStatus::success(&process.status) {
            bail!("command finished with {}", process.status);
        }

        let mut outputs = HashMap::new();
        if outputs_file.exists() {
            let output_content = read_to_string(&outputs_file).await?;
            outputs = parse_variables(output_content.lines());

            if outputs.is_empty() {
                debug!("the executed command created {} outputs", outputs.len());
            }
        }

        Ok(outputs)
    }

    pub async fn dispose(&self) -> Result<()> {
        remove_dir_all(&self.tmp_dir).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Machine, copy_path};
    use crate::logger::Logger;
    use bld_config::BldConfig;
    use bld_utils::sync::IntoArc;
    use std::{
        collections::HashMap,
        fs::{create_dir_all, read_to_string, remove_dir_all, write},
        path::Path,
        time::Duration,
    };
    use tokio::time::{sleep, timeout};
    use uuid::Uuid;

    #[tokio::test]
    async fn copy_path_copies_file_into_directory_target() {
        let config = BldConfig::default();
        let base = config.tmp_full_path(&format!("machine-copy-test-{}", Uuid::new_v4()));
        let source = base.join("file.txt");
        let target_dir = base.join("target");
        create_dir_all(&base).unwrap();
        create_dir_all(&target_dir).unwrap();
        write(&source, b"hello world").unwrap();

        copy_path(&source, &target_dir).await.unwrap();

        let content = read_to_string(target_dir.join("file.txt")).unwrap();
        assert_eq!(content, "hello world");

        let _ = remove_dir_all(&base);
    }

    #[tokio::test]
    async fn copy_path_copies_directory_tree() {
        let config = BldConfig::default();
        let base = config.tmp_full_path(&format!("machine-copy-test-{}", Uuid::new_v4()));
        let source = base.join("source");
        let nested = source.join("nested");
        let target = base.join("target");
        create_dir_all(&nested).unwrap();
        write(source.join("root.txt"), b"root file").unwrap();
        write(nested.join("nested.txt"), b"nested file").unwrap();

        copy_path(&source, &target).await.unwrap();

        let root_content = read_to_string(target.join("root.txt")).unwrap();
        let nested_content = read_to_string(target.join("nested").join("nested.txt")).unwrap();
        assert_eq!(root_content, "root file");
        assert_eq!(nested_content, "nested file");

        let _ = remove_dir_all(&base);
    }

    #[tokio::test]
    async fn copy_from_resolves_relative_path_against_tmp_dir() {
        let config = BldConfig::default().into_arc();
        let id = format!("machine-copy-from-test-{}", Uuid::new_v4());
        let machine = Machine::new(
            &id,
            config.clone(),
            &HashMap::new(),
            HashMap::new().into_arc(),
        )
        .await
        .unwrap();
        write(Path::new(&machine.tmp_dir).join("out.txt"), b"hello").unwrap();
        let staging = config.tmp_full_path(&format!("{id}-staging"));
        create_dir_all(&staging).unwrap();

        machine
            .copy_from("out.txt", &staging.display().to_string())
            .await
            .unwrap();

        assert_eq!(read_to_string(staging.join("out.txt")).unwrap(), "hello");

        let _ = remove_dir_all(&staging);
        machine.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn copy_into_resolves_relative_path_against_tmp_dir() {
        let config = BldConfig::default().into_arc();
        let id = format!("machine-copy-into-test-{}", Uuid::new_v4());
        let machine = Machine::new(
            &id,
            config.clone(),
            &HashMap::new(),
            HashMap::new().into_arc(),
        )
        .await
        .unwrap();
        let source = config.tmp_full_path(&format!("{id}-source"));
        create_dir_all(&source).unwrap();
        write(source.join("file.txt"), b"hello").unwrap();

        machine
            .copy_into(&source.display().to_string(), "in")
            .await
            .unwrap();

        let copied = Path::new(&machine.tmp_dir).join("in").join("file.txt");
        assert_eq!(read_to_string(copied).unwrap(), "hello");

        let _ = remove_dir_all(&source);
        machine.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn dispose_keeps_the_directory_of_a_different_machine() {
        let config = BldConfig::default().into_arc();
        let pipeline_env = HashMap::new();
        let env = HashMap::new().into_arc();
        let first_id = format!("machine-dispose-test-{}", Uuid::new_v4());
        let second_id = format!("machine-dispose-test-{}", Uuid::new_v4());

        let first = Machine::new(&first_id, config.clone(), &pipeline_env, env.clone())
            .await
            .unwrap();
        let second = Machine::new(&second_id, config.clone(), &pipeline_env, env)
            .await
            .unwrap();

        let second_file = Path::new(&second.tmp_dir).join("shared.txt");
        write(&second_file, b"data").unwrap();

        first.dispose().await.unwrap();

        assert!(!Path::new(&first.tmp_dir).exists());
        assert!(Path::new(&second.tmp_dir).is_dir());
        assert_eq!(read_to_string(&second_file).unwrap(), "data");

        let _ = remove_dir_all(&second.tmp_dir);
    }

    #[tokio::test]
    async fn sh_applies_extra_env_over_the_platform_env() {
        let config = BldConfig {
            root_dir: std::env::temp_dir().display().to_string(),
            ..Default::default()
        }
        .into_arc();
        let id = format!("machine-extra-env-test-{}", Uuid::new_v4());
        let platform_env: HashMap<String, String> = [
            ("KEPT".to_string(), "platform".to_string()),
            ("OVERRIDDEN".to_string(), "platform".to_string()),
        ]
        .into_iter()
        .collect();
        let machine = Machine::new(&id, config, &HashMap::new(), platform_env.into_arc())
            .await
            .unwrap();
        let extra_env: HashMap<String, String> = [
            ("OVERRIDDEN".to_string(), "step".to_string()),
            ("ADDED".to_string(), "step".to_string()),
        ]
        .into_iter()
        .collect();

        let outputs = machine
            .sh(
                Logger::mock().into_arc(),
                Some("sh"),
                &None,
                Some(&extra_env),
                "echo \"kept=$KEPT\" >> $BLD_OUTPUTS && echo \"overridden=$OVERRIDDEN\" >> $BLD_OUTPUTS && echo \"added=$ADDED\" >> $BLD_OUTPUTS",
            )
            .await
            .unwrap();

        assert_eq!(outputs.get("kept"), Some(&"platform".to_string()));
        assert_eq!(outputs.get("overridden"), Some(&"step".to_string()));
        assert_eq!(outputs.get("added"), Some(&"step".to_string()));

        machine.dispose().await.unwrap();
    }

    #[tokio::test]
    async fn dropping_a_running_shell_kills_its_process() {
        let config = BldConfig {
            root_dir: std::env::temp_dir().display().to_string(),
            ..Default::default()
        }
        .into_arc();
        let id = format!("machine-kill-on-drop-test-{}", Uuid::new_v4());
        let machine = Machine::new(&id, config, &HashMap::new(), HashMap::new().into_arc())
            .await
            .unwrap();
        let marker = Path::new(&machine.tmp_dir).join("marker");

        let result = timeout(
            Duration::from_millis(300),
            machine.sh(
                Logger::mock().into_arc(),
                None,
                &None,
                None,
                "sleep 1 && echo x > marker",
            ),
        )
        .await;
        assert!(result.is_err(), "expected the shell to still be running");

        sleep(Duration::from_millis(1500)).await;
        assert!(!marker.exists(), "expected the shell process to be killed");

        machine.dispose().await.unwrap();
    }
}
