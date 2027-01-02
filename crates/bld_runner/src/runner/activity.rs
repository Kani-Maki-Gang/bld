use std::{future::Future, sync::Arc};

use anyhow::{Result, bail};
use bld_core::context::Context;
use bld_models::dtos::{SupervisorMessages, WorkerMessages};
use tokio::sync::{
    Mutex,
    mpsc::{Receiver, Sender},
};
use tracing::{debug, error};

struct Inner {
    running: usize,
    waiting: usize,
    parked: bool,
    replies: Option<Receiver<SupervisorMessages>>,
}

/// Tracks how many jobs of a run are running and how many wait for a remote run. It is shared
/// with the child pipelines and actions of the run, since they all use the same worker slot.
///
/// A run is waiting when at least one of its jobs waits and none of them are running. A waiting
/// run gives its worker slot back to the supervisor and asks for one again before it continues.
pub struct RunActivity {
    run_id: String,
    context: Arc<Context>,
    ipc: Arc<Option<Sender<WorkerMessages>>>,
    inner: Mutex<Inner>,
}

impl RunActivity {
    /// Creates an instance with one running job, which stands for the root pipeline itself. A
    /// pipeline that spawns its jobs should hand it over to them, see [`SpawnedJobs`].
    pub fn new(
        run_id: &str,
        context: Arc<Context>,
        ipc: Arc<Option<Sender<WorkerMessages>>>,
        replies: Option<Receiver<SupervisorMessages>>,
    ) -> Self {
        Self {
            run_id: run_id.to_owned(),
            context,
            ipc,
            inner: Mutex::new(Inner {
                running: 1,
                waiting: 0,
                parked: false,
                replies,
            }),
        }
    }

    #[cfg(test)]
    pub fn mock() -> Arc<Self> {
        let context = Arc::new(Context::mock());
        Arc::new(Self::new("", context, Arc::new(None), None))
    }

    pub fn spawn_jobs(&self) -> SpawnedJobs<'_> {
        SpawnedJobs {
            activity: self,
            finished: 1,
        }
    }

    async fn job_started(&self) {
        self.inner.lock().await.running += 1;
    }

    async fn jobs_finished(&self, count: usize) {
        // The jobs of a cancelled run stop at any point, so its counts can't be trusted.
        if count == 0 || self.context.is_cancelled() {
            return;
        }
        let mut inner = self.inner.lock().await;
        inner.running = inner.running.saturating_sub(count);
        self.park_if_waiting(&mut inner).await;
    }

    /// Runs work that waits for another resource, with the calling job marked as waiting.
    pub async fn wait<T>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        self.begin_wait().await?;
        let result = work.await;
        self.end_wait().await;
        result
    }

    async fn begin_wait(&self) -> Result<()> {
        let mut inner = self.inner.lock().await;
        if inner.waiting == 0
            && self
                .request(&mut inner, WorkerMessages::BeginWait)
                .await
                .is_some_and(|x| x == SupervisorMessages::WaitRejected)
        {
            bail!(
                "too many runs have jobs that wait for remote runs, the limit is set by the supervisor's max_waiting option"
            );
        }
        inner.waiting += 1;
        inner.running = inner.running.saturating_sub(1);
        self.park_if_waiting(&mut inner).await;
        Ok(())
    }

    async fn end_wait(&self) {
        let mut inner = self.inner.lock().await;
        if inner.parked {
            debug!("requesting a worker slot in order to resume the run");
            self.request(&mut inner, WorkerMessages::Resume).await;
            inner.parked = false;
            let _ = self
                .context
                .set_pipeline_as_running(self.run_id.to_owned())
                .await
                .inspect_err(|e| error!("unable to set the run as running: {e}"));
        }
        inner.waiting = inner.waiting.saturating_sub(1);
        inner.running += 1;
        if inner.waiting == 0 {
            self.send(WorkerMessages::EndWait).await;
        }
    }

    async fn park_if_waiting(&self, inner: &mut Inner) {
        if inner.parked || inner.running > 0 || inner.waiting == 0 {
            return;
        }
        debug!("all active jobs are waiting, releasing the worker slot");
        inner.parked = true;
        let _ = self
            .context
            .set_pipeline_as_waiting(self.run_id.to_owned())
            .await
            .inspect_err(|e| error!("unable to set the run as waiting: {e}"));
        self.send(WorkerMessages::Park).await;
    }

    async fn send(&self, message: WorkerMessages) -> bool {
        match Option::as_ref(&self.ipc) {
            Some(ipc) => ipc.send(message).await.is_ok(),
            None => false,
        }
    }

    /// Sends a message to the supervisor and waits for its reply. Without a connection to a
    /// supervisor there is nobody to manage the slots, so the run continues without a reply.
    async fn request(
        &self,
        inner: &mut Inner,
        message: WorkerMessages,
    ) -> Option<SupervisorMessages> {
        if !self.send(message).await {
            return None;
        }
        inner.replies.as_mut()?.recv().await
    }
}

/// Keeps the activity of a run up to date while a pipeline runs its jobs in separate tasks.
///
/// The pipeline itself counts as a running job. Its first jobs take its place, and it takes the
/// place of the last one that finishes. This way the count never drops to zero in between, which
/// would release the slot of a run that isn't waiting.
pub struct SpawnedJobs<'a> {
    activity: &'a RunActivity,
    /// The finished jobs that are still counted as running, including the replaced pipeline.
    finished: usize,
}

impl SpawnedJobs<'_> {
    pub async fn started(&self) {
        self.activity.job_started().await;
    }

    pub fn finished(&mut self) {
        self.finished += 1;
    }

    /// Stops counting the finished jobs as running. Jobs that were unblocked by them should be
    /// started first.
    pub async fn release_finished(&mut self) {
        let finished = std::mem::take(&mut self.finished);
        self.activity.jobs_finished(finished).await;
    }

    /// Called when there are no jobs left, so that the pipeline counts as running again.
    pub async fn complete(self) {
        self.activity
            .jobs_finished(self.finished.saturating_sub(1))
            .await;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bld_utils::sync::IntoArc;
    use tokio::{
        sync::{mpsc::channel, oneshot},
        time::timeout,
    };

    use super::*;

    struct Supervisor {
        rx: Receiver<WorkerMessages>,
        tx: Sender<SupervisorMessages>,
    }

    impl Supervisor {
        async fn expect(&mut self, name: &str) {
            let message = timeout(Duration::from_secs(5), self.rx.recv())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {name}"))
                .unwrap();
            assert_eq!(format!("{message:?}"), name);
        }

        async fn reply(&self, message: SupervisorMessages) {
            self.tx.send(message).await.unwrap();
        }

        async fn expect_nothing(&mut self) {
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(self.rx.try_recv().is_err());
        }
    }

    fn create() -> (Arc<RunActivity>, Supervisor) {
        let (ipc_tx, rx) = channel(16);
        let (tx, replies) = channel(16);
        let context = Context::mock().into_arc();
        let activity = RunActivity::new("run", context, Some(ipc_tx).into_arc(), Some(replies));
        (activity.into_arc(), Supervisor { rx, tx })
    }

    fn spawn_wait(
        activity: &Arc<RunActivity>,
    ) -> (oneshot::Sender<()>, tokio::task::JoinHandle<Result<()>>) {
        let (tx, rx) = oneshot::channel::<()>();
        let activity = activity.clone();
        let handle = tokio::spawn(async move {
            activity
                .wait(async move { rx.await.map_err(Into::into) })
                .await
        });
        (tx, handle)
    }

    #[tokio::test]
    async fn a_single_waiting_job_parks_the_run_until_it_gets_a_slot() {
        let (activity, mut supervisor) = create();
        let (done, handle) = spawn_wait(&activity);
        supervisor.expect("BeginWait").await;
        supervisor.reply(SupervisorMessages::WaitAccepted).await;
        supervisor.expect("Park").await;

        done.send(()).unwrap();
        supervisor.expect("Resume").await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!handle.is_finished());

        supervisor.reply(SupervisorMessages::Resumed).await;
        handle.await.unwrap().unwrap();
        supervisor.expect("EndWait").await;
    }

    #[tokio::test]
    async fn a_run_with_a_running_and_a_waiting_job_keeps_its_slot() {
        let (activity, mut supervisor) = create();
        activity.job_started().await;
        let (done, handle) = spawn_wait(&activity);
        supervisor.expect("BeginWait").await;
        supervisor.reply(SupervisorMessages::WaitAccepted).await;
        supervisor.expect_nothing().await;

        done.send(()).unwrap();
        handle.await.unwrap().unwrap();
        supervisor.expect("EndWait").await;
    }

    #[tokio::test]
    async fn a_run_is_parked_when_its_last_running_job_finishes() {
        let (activity, mut supervisor) = create();
        activity.job_started().await;
        let (_done, _handle) = spawn_wait(&activity);
        supervisor.expect("BeginWait").await;
        supervisor.reply(SupervisorMessages::WaitAccepted).await;
        supervisor.expect_nothing().await;

        activity.jobs_finished(1).await;
        supervisor.expect("Park").await;
    }

    #[tokio::test]
    async fn two_waiting_jobs_are_registered_and_resumed_once() {
        let (activity, mut supervisor) = create();
        activity.job_started().await;
        let (first_done, first) = spawn_wait(&activity);
        supervisor.expect("BeginWait").await;
        supervisor.reply(SupervisorMessages::WaitAccepted).await;
        supervisor.expect_nothing().await;
        let (second_done, second) = spawn_wait(&activity);
        supervisor.expect("Park").await;

        first_done.send(()).unwrap();
        supervisor.expect("Resume").await;
        second_done.send(()).unwrap();
        supervisor.reply(SupervisorMessages::Resumed).await;
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        supervisor.expect("EndWait").await;
        supervisor.expect_nothing().await;
    }

    #[tokio::test]
    async fn a_rejected_wait_fails_without_starting_the_work() {
        let (activity, mut supervisor) = create();
        supervisor.reply(SupervisorMessages::WaitRejected).await;
        let result: Result<()> = activity
            .wait(async { panic!("the remote run shouldn't have started") })
            .await;
        assert!(result.unwrap_err().to_string().contains("max_waiting"));
        supervisor.expect("BeginWait").await;

        // The job continues as a running one, so a later attempt is registered again.
        supervisor.reply(SupervisorMessages::WaitAccepted).await;
        supervisor.reply(SupervisorMessages::Resumed).await;
        activity.wait(async { Ok(()) }).await.unwrap();
        supervisor.expect("BeginWait").await;
        supervisor.expect("Park").await;
    }

    #[tokio::test]
    async fn the_error_of_the_work_is_returned_after_resuming() {
        let (activity, mut supervisor) = create();
        supervisor.reply(SupervisorMessages::WaitAccepted).await;
        supervisor.reply(SupervisorMessages::Resumed).await;
        let result: Result<()> = activity.wait(async { bail!("remote failed") }).await;
        assert_eq!(result.unwrap_err().to_string(), "remote failed");
        for name in ["BeginWait", "Park", "Resume", "EndWait"] {
            supervisor.expect(name).await;
        }
    }

    #[tokio::test]
    async fn a_lost_supervisor_does_not_block_the_run() {
        let (activity, supervisor) = create();
        drop(supervisor);
        let work = activity.wait(async { Ok(1) });
        let value = timeout(Duration::from_secs(5), work).await.unwrap();
        assert_eq!(value.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_run_without_a_supervisor_only_runs_the_work() {
        let context = Context::mock().into_arc();
        let activity = RunActivity::new("run", context, None.into_arc(), None);
        assert_eq!(activity.wait(async { Ok(1) }).await.unwrap(), 1);
    }
}
