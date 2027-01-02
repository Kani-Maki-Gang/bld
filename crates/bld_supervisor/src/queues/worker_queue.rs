use actix_web::{rt::spawn, web::Data};
use anyhow::{Error, Result, anyhow};
use bld_config::BldConfig;
use bld_core::{platform::docker, workers::Worker};
use bld_models::{
    pipeline_run_containers::{self, PRC_STATE_REMOVED},
    pipeline_runs::{self, PR_STATE_FAULTED, PR_STATE_FINISHED, PR_STATE_QUEUED},
};
use bld_utils::sync::IntoArc;
use bollard::{Docker, container::RemoveContainerOptions, errors::Error as BollardError};
use sea_orm::DatabaseConnection;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    time::{MissedTickBehavior, interval},
};
use tracing::{debug, error, info};

use super::worker_slots::{RemovedWorker, WorkerSlots};

const EXITED_WORKERS_INTERVAL: Duration = Duration::from_secs(5);

fn oneshot_send_err<T>(_: T) -> Error {
    anyhow!("oneshot receiver dropped")
}

#[derive(Debug)]
pub enum WorkerQueueMessage {
    BeginWait {
        pid: u32,
        resp_tx: oneshot::Sender<bool>,
    },
    EndWait {
        pid: u32,
    },
    Park {
        pid: u32,
    },
    Resume {
        pid: u32,
        resp_tx: oneshot::Sender<()>,
    },
    Enqueue {
        worker: Box<Worker>,
        resp_tx: oneshot::Sender<Result<()>>,
    },
    Dequeue {
        pid: u32,
        resp_tx: oneshot::Sender<Result<()>>,
    },
    Stop {
        run_id: String,
        resp_tx: oneshot::Sender<Result<()>>,
    },
    Contains {
        pid: u32,
        resp_tx: oneshot::Sender<bool>,
    },
}

/// The WorkerQueueReceiver is initialized with a capacity of active workers.
/// If there are more workers than the specified capacity, the queue manager
/// will add them to a backlog based on when they were enqueued. Workers that
/// only wait for remote runs are put aside and don't count towards the capacity.
struct WorkerQueueReceiver {
    slots: WorkerSlots<Worker>,
    conn: Data<DatabaseConnection>,
    docker: Arc<Docker>,
    rx: mpsc::Receiver<WorkerQueueMessage>,
}

impl WorkerQueueReceiver {
    pub async fn new(
        capacity: usize,
        config: Data<BldConfig>,
        conn: Data<DatabaseConnection>,
        rx: mpsc::Receiver<WorkerQueueMessage>,
    ) -> Result<Self> {
        let max_waiting = config.local.supervisor.max_waiting.try_into()?;

        // The backlog only exists in memory, so runs that were queued in a previous supervisor
        // process will never start.
        pipeline_runs::update_queued_to_faulted(conn.as_ref()).await?;

        let docker = docker(config.as_ref(), None)?.into_arc();
        let docker_clone = docker.clone();
        let conn_clone = conn.clone();

        spawn(async move {
            if let Err(e) = try_cleanup_containers(docker_clone, conn_clone).await {
                error!("error while cleaning up containers, {e}");
            }
        });

        Ok(Self {
            slots: WorkerSlots::new(capacity, max_waiting),
            conn,
            docker,
            rx,
        })
    }

    pub async fn receive(mut self) -> Result<()> {
        let mut exited_interval = interval(EXITED_WORKERS_INTERVAL);
        exited_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            let msg = tokio::select! {
                msg = self.rx.recv() => match msg {
                    Some(msg) => msg,
                    None => break,
                },
                _ = exited_interval.tick() => {
                    self.remove_exited().await;
                    continue;
                }
            };
            match msg {
                WorkerQueueMessage::BeginWait { pid, resp_tx } => {
                    let _ = resp_tx.send(self.slots.begin_wait(pid));
                }
                WorkerQueueMessage::EndWait { pid } => self.slots.end_wait(pid),
                WorkerQueueMessage::Park { pid } => {
                    debug!("worker with pid: {pid} is waiting, releasing its slot");
                    self.slots.park(pid);
                    self.fill_slots().await;
                }
                WorkerQueueMessage::Resume { pid, resp_tx } => self.slots.resume(pid, resp_tx),
                WorkerQueueMessage::Enqueue { worker, resp_tx } => {
                    let result = self.enqueue(worker).await;
                    resp_tx.send(result).map_err(oneshot_send_err)?;
                }
                WorkerQueueMessage::Dequeue { pid, resp_tx } => {
                    let result = self.dequeue(pid).await;
                    resp_tx.send(result).map_err(oneshot_send_err)?;
                }
                WorkerQueueMessage::Stop { run_id, resp_tx } => {
                    let result = self.stop(run_id).await;
                    resp_tx.send(result).map_err(oneshot_send_err)?;
                }
                WorkerQueueMessage::Contains { pid, resp_tx } => {
                    let result = self.slots.contains(pid);
                    resp_tx.send(result).map_err(oneshot_send_err)?;
                }
            }
        }
        Ok(())
    }

    fn activate(&mut self, mut worker: Worker) -> Result<()> {
        worker.spawn().map_err(|e| {
            error!("{e}");
            e
        })?;
        self.slots.activate(worker);
        Ok(())
    }

    /// Spawns a worker, or sets its run as faulted if that isn't possible, since anything that
    /// waits for the run would otherwise never find out that it won't start.
    async fn activate_or_fault(&mut self, worker: Worker) -> Result<()> {
        let run_id = worker.get_run_id().to_owned();
        let result = self.activate(worker);
        if result.is_err() {
            self.set_faulted(&run_id).await;
        }
        result
    }

    async fn set_faulted(&self, run_id: &str) {
        let _ = pipeline_runs::update_state(self.conn.as_ref(), run_id, PR_STATE_FAULTED)
            .await
            .inspect_err(|e| error!("could not set run {run_id} as faulted, {e}"));
    }

    async fn add_backlog(&mut self, worker: Box<Worker>) -> Result<()> {
        pipeline_runs::update_state(self.conn.as_ref(), worker.get_run_id(), PR_STATE_QUEUED)
            .await?;
        self.slots.queue(*worker);
        Ok(())
    }

    /// Hands out the free slots, first to the workers that want to resume and then to the
    /// ones in the backlog.
    async fn fill_slots(&mut self) {
        self.slots.grant_resuming();
        while let Some(worker) = self.slots.next_queued() {
            let _ = self.activate_or_fault(worker).await;
        }
    }

    async fn after_removal(&mut self) {
        self.fill_slots().await;

        let docker = self.docker.clone();
        let conn = self.conn.clone();
        spawn(async move {
            if let Err(e) = try_cleanup_containers(docker, conn).await {
                error!("error while cleaning up containers, {e}");
            }
        });
    }

    /// Used to spawn the child process of the worker and add it to the active workers vector.
    async fn enqueue(&mut self, item: Box<Worker>) -> Result<()> {
        if self.slots.has_free_slot() {
            self.activate_or_fault(*item).await
        } else {
            self.add_backlog(item).await
        }
    }

    /// This method will check for a worker that have finished executing and will remove them from
    /// the active workers collection. It will pop the appropriate amount of workers from the
    /// backlog vector, spawn them and add them as active.
    async fn dequeue(&mut self, pid: u32) -> Result<()> {
        if let Some(mut worker) = self.slots.remove_by_pid(pid)
            && let Err(e) = try_cleanup_process(self.conn.clone(), &mut worker).await
        {
            error!("error while cleaning up worker process, {e}");
        }

        self.after_removal().await;
        Ok(())
    }

    /// Workers are normally removed when their connection closes, but one that exits before it
    /// has identified itself would hold its slot forever.
    async fn remove_exited(&mut self) {
        let exited = self.slots.remove_exited();
        if exited.is_empty() {
            return;
        }
        for mut worker in exited {
            debug!("removing exited worker of run {}", worker.get_run_id());
            if let Err(e) = try_cleanup_process(self.conn.clone(), &mut worker).await {
                error!("error while cleaning up worker process, {e}");
            }
        }
        self.after_removal().await;
    }

    async fn stop(&mut self, run_id: String) -> Result<()> {
        match self.slots.remove_by_run_id(&run_id) {
            Some(RemovedWorker::Spawned(mut worker)) => {
                if let Err(e) = worker.stop().await {
                    error!("error while stopping worker process: {e}");
                }
                if let Err(e) = try_cleanup_process(self.conn.clone(), &mut worker).await {
                    error!("error while cleaning up worker process, {e}");
                }
                self.after_removal().await;
            }
            Some(RemovedWorker::Queued(_)) => self.set_faulted(&run_id).await,
            None => {}
        }

        Ok(())
    }
}

pub struct WorkerQueueSender {
    tx: mpsc::Sender<WorkerQueueMessage>,
}

impl WorkerQueueSender {
    pub fn new(tx: mpsc::Sender<WorkerQueueMessage>) -> Self {
        Self { tx }
    }

    pub async fn enqueue(&self, worker: Box<Worker>) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        let message = WorkerQueueMessage::Enqueue { worker, resp_tx };

        self.tx.send(message).await.map_err(|e| anyhow!(e))?;

        resp_rx.await?
    }

    pub async fn dequeue(&self, pid: u32) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        let message = WorkerQueueMessage::Dequeue { pid, resp_tx };

        self.tx.send(message).await.map_err(|e| anyhow!(e))?;

        resp_rx.await?
    }

    pub async fn stop(&self, run_id: &str) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        let message = WorkerQueueMessage::Stop {
            run_id: run_id.to_owned(),
            resp_tx,
        };

        self.tx.send(message).await.map_err(|e| anyhow!(e))?;

        resp_rx.await?
    }

    /// Returns false when too many workers are already waiting for remote runs.
    pub async fn begin_wait(&self, pid: u32) -> Result<bool> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.send(WorkerQueueMessage::BeginWait { pid, resp_tx })
            .await?;
        resp_rx.await.map_err(|e| anyhow!(e))
    }

    pub async fn end_wait(&self, pid: u32) -> Result<()> {
        self.send(WorkerQueueMessage::EndWait { pid }).await
    }

    pub async fn park(&self, pid: u32) -> Result<()> {
        self.send(WorkerQueueMessage::Park { pid }).await
    }

    /// Completes once the worker has a slot again.
    pub async fn resume(&self, pid: u32) -> Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.send(WorkerQueueMessage::Resume { pid, resp_tx })
            .await?;
        resp_rx.await.map_err(|e| anyhow!(e))
    }

    async fn send(&self, message: WorkerQueueMessage) -> Result<()> {
        self.tx.send(message).await.map_err(|e| anyhow!(e))
    }

    pub async fn contains(&self, pid: u32) -> Result<bool> {
        let (resp_tx, resp_rx) = oneshot::channel();
        let message = WorkerQueueMessage::Contains { pid, resp_tx };

        self.tx.send(message).await.map_err(|e| anyhow!(e))?;

        resp_rx.await.map_err(|e| anyhow!(e))
    }
}

pub async fn worker_queue_channel(
    capacity: usize,
    config: Data<BldConfig>,
    conn: Data<DatabaseConnection>,
) -> Result<WorkerQueueSender> {
    let (tx, rx) = mpsc::channel(4096);
    let receiver = WorkerQueueReceiver::new(capacity, config, conn, rx).await?;

    spawn(async move {
        if let Err(e) = receiver.receive().await {
            error!("{e}");
        }
    });

    Ok(WorkerQueueSender::new(tx))
}

/// This function will call the clean up method for the worker and check
/// the current state of the run id. If the state isn't faulted or finished then
/// the worker did not complete successfully so it will be set to faulted and all
/// of its associated containers will be set as faulted in order to be cleaned up later.
async fn try_cleanup_process(conn: Data<DatabaseConnection>, worker: &mut Worker) -> Result<()> {
    debug!("starting worker process cleanup");

    let conn = conn.as_ref();

    if let Err(e) = worker.cleanup().await {
        error!("error when trying to cleanup the worker process, {e}");
    }

    let run_id = worker.get_run_id();
    let run = pipeline_runs::select_by_id(conn, run_id).await?;

    if run.state != PR_STATE_FINISHED && run.state != PR_STATE_FAULTED {
        let _ = pipeline_runs::update_state(conn, run_id, PR_STATE_FAULTED).await;
    }

    let _ = pipeline_run_containers::update_running_containers_to_faulted(conn, run_id).await;

    Ok(())
}

/// This function will fetch all containers with faulted state or those in active state
/// with runs that have either finished or faulted, and try to stop and remove them using the docker
/// engine API and then set their state as removed.
pub async fn try_cleanup_containers(
    docker: Arc<Docker>,
    conn: Data<DatabaseConnection>,
) -> Result<()> {
    let run_containers = pipeline_run_containers::select_in_invalid_state(conn.as_ref()).await?;

    info!("found {} containers in invalid state", run_containers.len());

    for info in run_containers {
        let container_found = match docker.stop_container(&info.container_id, None).await {
            // container doesn't exist, move to the next part
            Err(BollardError::DockerResponseServerError {
                status_code: 404, ..
            }) => false,
            Err(e) => {
                error!("could not stop container {}, {:?}", info.container_id, e);
                true
            }
            _ => true,
        };

        if container_found {
            let remove_opts = RemoveContainerOptions {
                force: true,
                ..Default::default()
            };
            match docker
                .remove_container(&info.container_id, Some(remove_opts))
                .await
            {
                // container doesn't exist, move to the next part
                Err(BollardError::DockerResponseServerError {
                    status_code: 404, ..
                }) => {}
                Err(e) => {
                    error!("could not remove container {}, {:?}", info.container_id, e);
                    continue;
                }
                _ => {}
            }
        }

        let _ =
            pipeline_run_containers::update_state(conn.as_ref(), &info.id, PRC_STATE_REMOVED).await;
    }

    Ok(())
}
