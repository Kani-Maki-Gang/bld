use std::{
    collections::HashMap, future::Future, net::SocketAddr, path::PathBuf, pin::Pin, sync::Arc,
};

use anyhow::{Result, anyhow, bail};
use async_ssh2_lite::{AsyncSession, AsyncSftp, TokioTcpStream, ssh2::ExtendedData};
use bld_config::{BldConfig, definitions::BLD_OUTPUTS_ENV_VAR_V3, path};
use bld_utils::{sync::IntoArc, variables::parse_variables};
use futures_util::{
    AsyncReadExt as FuturesUtilAsyncReadExt, AsyncWriteExt as FuturesUtilAsyncWriteExt,
};
use tokio::{
    fs::{File, OpenOptions, create_dir},
    io::{AsyncReadExt, AsyncWriteExt},
};
use tracing::{debug, error};
use uuid::Uuid;
use walkdir::WalkDir;

use super::{cd_command, sh_quote};
use crate::logger::Logger;

type RecursiveFuture = Pin<Box<dyn Future<Output = Result<()>>>>;

fn outputs_dir(id: &str) -> PathBuf {
    path!["/tmp", format!("bld_outputs_{id}")]
}

fn command_with_env(
    env: &HashMap<String, String>,
    extra_env: Option<&HashMap<String, String>>,
    outputs_file: &str,
    shell: Option<&str>,
    working_dir: &Option<String>,
    input: &str,
) -> String {
    let mut merged: HashMap<&str, &str> =
        env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    merged.extend(
        extra_env
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.as_str(), v.as_str())),
    );
    let mut vars: Vec<(&str, &str)> = merged.into_iter().collect();
    vars.sort();
    vars.push((BLD_OUTPUTS_ENV_VAR_V3, outputs_file));

    let exports: Vec<String> = vars
        .into_iter()
        .map(|(k, v)| format!("{k}={}", sh_quote(v)))
        .collect();

    let mut command = format!("export {} && ", exports.join(" "));
    if let Some(wd) = working_dir {
        command.push_str(&cd_command(wd));
    }
    match shell {
        Some(shell) => command.push_str(&format!("{shell} -c {}", sh_quote(input))),
        None => command.push_str(input),
    }
    command
}

pub enum SshAuthOptions<'a> {
    Keys {
        public_key: Option<&'a str>,
        private_key: &'a str,
    },
    Password {
        password: &'a str,
    },
    Agent,
}

pub struct SshConnectOptions<'a> {
    pub host: &'a str,
    pub port: u16,
    pub user: &'a str,
    pub auth: SshAuthOptions<'a>,
}

impl<'a> SshConnectOptions<'a> {
    pub fn new(host: &'a str, port: u16, user: &'a str, auth: SshAuthOptions<'a>) -> Self {
        Self {
            host,
            port,
            user,
            auth,
        }
    }
}

pub struct SshExecutionOptions<'a> {
    pub config: Arc<BldConfig>,
    pub pipeline_env: &'a HashMap<String, String>,
    pub env: Arc<HashMap<String, String>>,
}

impl<'a> SshExecutionOptions<'a> {
    pub fn new(
        config: Arc<BldConfig>,
        pipeline_env: &'a HashMap<String, String>,
        env: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            config,
            pipeline_env,
            env,
        }
    }
}

pub struct Ssh {
    id: String,
    session: AsyncSession<TokioTcpStream>,
    env: HashMap<String, String>,
    outputs_dir: PathBuf,
}

impl Ssh {
    pub async fn new<'a>(
        connect: SshConnectOptions<'a>,
        execution: SshExecutionOptions<'a>,
    ) -> Result<Self> {
        let addr: SocketAddr = format!("{}:{}", connect.host, connect.port).parse()?;
        let mut session = AsyncSession::<TokioTcpStream>::connect(addr, None).await?;
        session.handshake().await?;

        let id = Uuid::new_v4().to_string();
        let mut instance = Self {
            outputs_dir: outputs_dir(&id),
            id,
            session,
            env: HashMap::new(),
        };
        instance.set_auth(connect.user, &connect.auth).await?;
        instance.set_env(execution.pipeline_env, execution.env);

        instance
            .run_internal_cmd(vec![
                "mkdir",
                "-p",
                &instance.outputs_dir.display().to_string(),
            ])
            .await?;

        Ok(instance)
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    async fn set_auth<'a>(&mut self, user: &'a str, auth: &SshAuthOptions<'a>) -> Result<()> {
        match auth {
            SshAuthOptions::Agent => {
                self.session.userauth_agent(user).await?;
            }
            SshAuthOptions::Password { password } => {
                self.session.userauth_password(user, password).await?;
            }
            SshAuthOptions::Keys {
                public_key,
                private_key,
            } => {
                let public_key = public_key.map(|p| path![p]);
                let private_key = path![private_key];
                self.session
                    .userauth_pubkey_file(user, public_key.as_deref(), &private_key, None)
                    .await?;
            }
        }
        Ok(())
    }

    fn set_env(
        &mut self,
        pipeline_env: &HashMap<String, String>,
        env: Arc<HashMap<String, String>>,
    ) {
        for (k, v) in pipeline_env.iter() {
            self.env.insert(k.to_string(), v.to_string());
        }

        for (k, v) in env.iter() {
            self.env.insert(k.to_string(), v.to_string());
        }
    }

    async fn copy_file_from(
        sftp: Arc<AsyncSftp<TokioTcpStream>>,
        from: PathBuf,
        to: PathBuf,
    ) -> Result<()> {
        debug!("fetching content of remote file {}", from.display());
        let mut remote_file = sftp.open(&from).await?;
        let mut content = String::new();
        remote_file.read_to_string(&mut content).await?;

        debug!("writing content to local file {}", to.display());
        let to = path![to];
        let mut local_file = if to.exists() {
            OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(to)
                .await?
        } else {
            File::create(to).await?
        };
        let bytes = content.as_bytes();
        local_file.write_all(bytes).await?;
        local_file.flush().await?;

        debug!("finished copying remote file from server");
        Ok(())
    }

    async fn traverse_and_copy_from_remote_directory(
        sftp: Arc<AsyncSftp<TokioTcpStream>>,
        from: PathBuf,
        to: PathBuf,
    ) -> RecursiveFuture {
        debug!(
            "starting copying contents from remote path {} to local path {}",
            from.display(),
            to.display()
        );
        Box::pin(async move {
            let remote_path = sftp.realpath(&from).await?;
            let remote_dir = sftp.readdir(&remote_path).await?;

            for (path, stat) in remote_dir.into_iter() {
                let file_name = path
                    .file_name()
                    .ok_or_else(|| anyhow!("unable to look up remote file name"))?;

                let to = path![&to, file_name];

                if stat.is_file() {
                    debug!(
                        "copying remote file {} to local path {}",
                        path.display(),
                        to.display()
                    );
                    Self::copy_file_from(sftp.clone(), path, to).await?;
                } else {
                    debug!("creating new local directory on path {}", to.display());
                    if let Err(e) = create_dir(&to).await {
                        debug!(
                            "tried to create local directory {} but encountered error {e}",
                            remote_path.display()
                        );
                    }

                    debug!("traversing remote path {}", path.display());
                    Self::traverse_and_copy_from_remote_directory(sftp.clone(), path, to)
                        .await
                        .await?;
                }
            }

            Ok(())
        })
    }

    pub async fn copy_from(&self, from: &str, to: &str) -> Result<()> {
        let sftp = self.session.sftp().await?.into_arc();
        let from = path![from];
        let to = path![to];
        let remote_path = sftp.realpath(&from).await?;

        debug!("remote path {} is a file", from.display());
        if remote_path.is_file() {
            Self::copy_file_from(sftp, from, to).await?;
            return Ok(());
        }

        debug!("creating new local directory on path {}", to.display());
        if let Err(e) = create_dir(&to).await {
            debug!(
                "tried to create local directory {} but encountered error {e}",
                remote_path.display()
            );
        }

        Self::traverse_and_copy_from_remote_directory(sftp, from, to)
            .await
            .await?;

        Ok(())
    }

    async fn copy_file_into(
        &self,
        sftp: &AsyncSftp<TokioTcpStream>,
        from: &str,
        to: &str,
    ) -> Result<()> {
        let mut local_file = File::open(&from).await?;
        let mut content = String::new();
        local_file.read_to_string(&mut content).await?;
        let bytes = content.as_bytes();

        let to = path![to];
        let mut remote_path_iter = to.iter().peekable();
        let mut remote_path = path![];
        while let Some(node) = remote_path_iter.next() {
            remote_path.push(node);
            if remote_path_iter.peek().is_none() {
                break;
            }
            if let Err(e) = sftp.mkdir(&remote_path, 0o777).await {
                debug!(
                    "tried to create remote directory {} but encountered error {e}",
                    remote_path.display()
                );
            } else {
                debug!("created remote directory {}", remote_path.display());
            }
        }

        debug!("creating target file {} using sftp", remote_path.display());
        let mut remote_file = sftp.create(&remote_path).await?;
        debug!("writing content to remote file");
        remote_file.write_all(bytes).await?;
        debug!("flushing remote file");
        remote_file.flush().await?;

        debug!("finished copying local file to server");
        Ok(())
    }

    pub async fn copy_into(&self, from: &str, to: &str) -> Result<()> {
        debug!("creating sftp channel for {to}");
        let sftp = self.session.sftp().await?;
        let from_path = path![from];

        if from_path.is_file() {
            debug!("starting copy of file {}", from_path.display());
            self.copy_file_into(&sftp, from, to).await?;
            return Ok(());
        }

        debug!("starting copy of directory {}", from_path.display());
        for dir_entry in WalkDir::new(from) {
            let Ok(dir_entry) = dir_entry.map(|e| e.into_path()).map_err(|e| error!("{e}")) else {
                continue;
            };

            if dir_entry.is_dir() {
                continue;
            }

            let to = path![to, dir_entry.strip_prefix(&from_path)?];

            debug!(
                "copying file {} to remote path {}",
                dir_entry.display(),
                to.display()
            );

            let from = dir_entry
                .to_str()
                .ok_or_else(|| anyhow!("unable to construct source path (from)"))?;

            let to = to
                .to_str()
                .ok_or_else(|| anyhow!("unable to construct destination path (to)"))?;

            self.copy_file_into(&sftp, from, to).await?;
        }
        Ok(())
    }

    async fn exec(&self, command: &str) -> Result<(String, i32)> {
        let mut channel = self.session.channel_session().await?;
        channel.handle_extended_data(ExtendedData::Merge).await?;
        channel.exec(command).await?;

        let mut output = String::new();
        FuturesUtilAsyncReadExt::read_to_string(&mut channel, &mut output).await?;

        channel.close().await?;
        channel.wait_close().await?;
        let exit_status = channel.exit_status()?;

        Ok((output, exit_status))
    }

    async fn run_internal_cmd(&self, cmd: Vec<&str>) -> Result<String> {
        debug!("running internal ssh command");
        let (output, exit_status) = self.exec(&cmd.join(" ")).await?;
        if exit_status != 0 {
            debug!("failed to run internal ssh command due to {output}");
            bail!("command finished with status {exit_status}");
        }
        Ok(output)
    }

    pub async fn sh(
        &self,
        logger: Arc<Logger>,
        shell: Option<&str>,
        working_dir: &Option<String>,
        env: Option<&HashMap<String, String>>,
        input: &str,
    ) -> Result<HashMap<String, String>> {
        let outputs_file = path![&self.outputs_dir, Uuid::new_v4().to_string()]
            .display()
            .to_string();

        let command = command_with_env(&self.env, env, &outputs_file, shell, working_dir, input);
        let (output, exit_status) = self.exec(&command).await?;

        logger.write(output).await?;

        if exit_status != 0 {
            bail!("command finished with status {exit_status}");
        }

        let outputs = self
            .run_internal_cmd(vec!["cat", &outputs_file])
            .await
            .unwrap_or_default();
        let outputs = parse_variables(outputs.lines());

        Ok(outputs)
    }

    pub async fn dispose(&mut self) -> Result<()> {
        let _ = self
            .run_internal_cmd(vec!["rm", "-r", &self.outputs_dir.display().to_string()])
            .await;
        self.session.disconnect(None, "", None).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{command_with_env, outputs_dir};
    use std::{collections::HashMap, path::PathBuf};

    #[test]
    fn outputs_dir_is_suffixed_with_the_platform_id() {
        assert_eq!(
            outputs_dir("abc"),
            PathBuf::from("/tmp").join("bld_outputs_abc")
        );
        assert_ne!(outputs_dir("abc"), outputs_dir("def"));
    }

    #[test]
    fn command_with_env_exports_variables_before_the_command() {
        let env: HashMap<String, String> = [
            ("B".to_string(), "two words".to_string()),
            ("A".to_string(), "it's".to_string()),
        ]
        .into_iter()
        .collect();

        let command = command_with_env(&env, None, "/tmp/bld_outputs/id", None, &None, "echo $A");

        assert_eq!(
            command,
            "export A='it'\\''s' B='two words' BLD_OUTPUTS='/tmp/bld_outputs/id' && echo $A"
        );
    }

    #[test]
    fn command_with_env_applies_extra_env_over_the_platform_env() {
        let env: HashMap<String, String> = [
            ("A".to_string(), "platform".to_string()),
            ("B".to_string(), "platform".to_string()),
        ]
        .into_iter()
        .collect();
        let extra_env: HashMap<String, String> = [
            ("B".to_string(), "step".to_string()),
            ("C".to_string(), "step".to_string()),
        ]
        .into_iter()
        .collect();

        let command = command_with_env(
            &env,
            Some(&extra_env),
            "tmp/bld_outputs/id",
            None,
            &None,
            "echo $B",
        );

        assert_eq!(
            command,
            "export A='platform' B='step' C='step' BLD_OUTPUTS='tmp/bld_outputs/id' && echo $B"
        );
    }

    #[test]
    fn command_with_env_changes_to_the_working_dir() {
        let command = command_with_env(
            &HashMap::new(),
            None,
            "/tmp/bld_outputs/id",
            None,
            &Some("/opt/my dir; echo injected".to_string()),
            "make\nmake test",
        );

        assert_eq!(
            command,
            "export BLD_OUTPUTS='/tmp/bld_outputs/id' && cd '/opt/my dir; echo injected' || exit\nmake\nmake test"
        );
    }

    #[test]
    fn command_with_env_runs_the_command_with_the_provided_shell() {
        let command = command_with_env(
            &HashMap::new(),
            None,
            "/tmp/bld_outputs/id",
            Some("sh"),
            &None,
            "echo 'hi'",
        );

        assert_eq!(
            command,
            "export BLD_OUTPUTS='/tmp/bld_outputs/id' && sh -c 'echo '\\''hi'\\'''"
        );
    }
}
