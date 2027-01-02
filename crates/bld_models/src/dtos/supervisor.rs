use serde::{Deserialize, Serialize};

pub static SERVER: &str = "server";
pub static WORKER: &str = "worker";

#[derive(Debug, Serialize, Deserialize)]
pub enum ServerMessages {
    Ack,
    Enqueue {
        pipeline: String,
        run_id: String,
        inputs: Option<Vec<String>>,
        env: Option<Vec<String>>,
    },
    Stop {
        run_id: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum WorkerMessages {
    Ack,
    WhoAmI {
        pid: u32,
    },
    /// The first job of the run is about to wait for a remote run.
    BeginWait,
    /// None of the jobs of the run wait for a remote run anymore.
    EndWait,
    /// Every active job of the run is waiting, so its slot can be used by another run.
    Park,
    /// A job of a parked run can continue, so the run needs a slot again.
    Resume,
    Completed,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum SupervisorMessages {
    WaitAccepted,
    WaitRejected,
    Resumed,
}
