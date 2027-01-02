use crate::queues::WorkerQueueSender;
use actix_web::{
    HttpRequest, Responder,
    rt::spawn,
    web::{self, Bytes, Data},
};
use actix_ws::Session;
use anyhow::{Result, anyhow};
use bld_models::dtos::{SupervisorMessages, WorkerMessages};
use bld_sock::session::{self, WebSocketMessage};
use futures::{StreamExt, stream::FuturesUnordered};
use std::{future::Future, pin::Pin};
use tracing::{debug, error, info};

type PendingReplies = FuturesUnordered<Pin<Box<dyn Future<Output = Result<SupervisorMessages>>>>>;

fn known_pid(worker_pid: &Option<u32>) -> Result<u32> {
    worker_pid.ok_or_else(|| anyhow!("worker hasn't sent a whoami message"))
}

/// Replies that depend on the worker queue are added to the pending ones instead of being awaited
/// here, since a worker can wait for a slot for a long time and its heartbeats should be served.
async fn handle_message(
    bytes: &Bytes,
    worker_pid: &mut Option<u32>,
    worker_queue_tx: &Data<WorkerQueueSender>,
    pending: &PendingReplies,
) -> Result<bool> {
    let msg: WorkerMessages = serde_json::from_slice(&bytes[..])?;
    match msg {
        WorkerMessages::Ack => {
            info!("a new worker connection was acknowledged");
        }
        WorkerMessages::WhoAmI { pid } => {
            info!("worker with pid: {pid} sent a whoami message");
            worker_pid.replace(pid);
        }
        WorkerMessages::BeginWait => {
            let pid = known_pid(worker_pid)?;
            let queue = worker_queue_tx.clone();
            pending.push(Box::pin(async move {
                Ok(if queue.begin_wait(pid).await? {
                    SupervisorMessages::WaitAccepted
                } else {
                    SupervisorMessages::WaitRejected
                })
            }));
        }
        WorkerMessages::EndWait => worker_queue_tx.end_wait(known_pid(worker_pid)?).await?,
        WorkerMessages::Park => worker_queue_tx.park(known_pid(worker_pid)?).await?,
        WorkerMessages::Resume => {
            let pid = known_pid(worker_pid)?;
            let queue = worker_queue_tx.clone();
            pending.push(Box::pin(async move {
                queue.resume(pid).await?;
                Ok(SupervisorMessages::Resumed)
            }));
        }
        WorkerMessages::Completed => {
            info!("worker just completed, starting cleanup");
            return Ok(true);
        }
    }
    Ok(false)
}

async fn send_reply(session: &mut Session, reply: Result<SupervisorMessages>) -> Result<()> {
    session.binary(serde_json::to_vec(&reply?)?).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queues::WorkerQueueMessage;
    use tokio::sync::mpsc::{Receiver, channel};

    struct Fixture {
        pid: Option<u32>,
        queue: Data<WorkerQueueSender>,
        queue_rx: Receiver<WorkerQueueMessage>,
        pending: PendingReplies,
    }

    impl Fixture {
        fn new(pid: Option<u32>) -> Self {
            let (tx, queue_rx) = channel(16);
            Self {
                pid,
                queue: Data::new(WorkerQueueSender::new(tx)),
                queue_rx,
                pending: PendingReplies::new(),
            }
        }

        async fn handle(&mut self, msg: &WorkerMessages) -> Result<bool> {
            let bytes = Bytes::from(serde_json::to_vec(msg).unwrap());
            handle_message(&bytes, &mut self.pid, &self.queue, &self.pending).await
        }
    }

    #[tokio::test]
    async fn handle_message_ack_does_not_set_pid_and_is_not_completed() {
        let mut fixture = Fixture::new(None);
        assert!(!fixture.handle(&WorkerMessages::Ack).await.unwrap());
        assert_eq!(fixture.pid, None);
    }

    #[tokio::test]
    async fn handle_message_who_am_i_sets_pid() {
        let mut fixture = Fixture::new(None);
        let completed = fixture.handle(&WorkerMessages::WhoAmI { pid: 42 }).await;
        assert!(!completed.unwrap());
        assert_eq!(fixture.pid, Some(42));
    }

    #[tokio::test]
    async fn handle_message_completed_signals_completion() {
        let mut fixture = Fixture::new(None);
        assert!(fixture.handle(&WorkerMessages::Completed).await.unwrap());
    }

    #[tokio::test]
    async fn handle_message_invalid_payload_errors() {
        let mut fixture = Fixture::new(None);
        let result = handle_message(
            &Bytes::from_static(b"not json"),
            &mut fixture.pid,
            &fixture.queue,
            &fixture.pending,
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn handle_message_park_releases_the_slot_of_the_worker() {
        let mut fixture = Fixture::new(Some(42));
        fixture.handle(&WorkerMessages::Park).await.unwrap();
        assert!(matches!(
            fixture.queue_rx.try_recv(),
            Ok(WorkerQueueMessage::Park { pid: 42 })
        ));
    }

    #[tokio::test]
    async fn handle_message_park_without_pid_errors() {
        let mut fixture = Fixture::new(None);
        assert!(fixture.handle(&WorkerMessages::Park).await.is_err());
    }

    #[tokio::test]
    async fn handle_message_begin_wait_replies_with_the_answer_of_the_queue() {
        for (accepted, expected) in [
            (true, SupervisorMessages::WaitAccepted),
            (false, SupervisorMessages::WaitRejected),
        ] {
            let mut fixture = Fixture::new(Some(42));
            fixture.handle(&WorkerMessages::BeginWait).await.unwrap();
            let (reply, _) = tokio::join!(fixture.pending.next(), async {
                let Some(WorkerQueueMessage::BeginWait { pid: 42, resp_tx }) =
                    fixture.queue_rx.recv().await
                else {
                    panic!("expected a begin wait message");
                };
                resp_tx.send(accepted).unwrap();
            });
            assert_eq!(reply.unwrap().unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn handle_message_resume_replies_once_the_slot_is_granted() {
        let mut fixture = Fixture::new(Some(42));
        fixture.handle(&WorkerMessages::Resume).await.unwrap();
        let (reply, _) = tokio::join!(fixture.pending.next(), async {
            let Some(WorkerQueueMessage::Resume { pid: 42, resp_tx }) =
                fixture.queue_rx.recv().await
            else {
                panic!("expected a resume message");
            };
            resp_tx.send(()).unwrap();
        });
        assert_eq!(reply.unwrap().unwrap(), SupervisorMessages::Resumed);
    }
}

pub async fn ws(
    req: HttpRequest,
    body: web::Payload,
    worker_queue_tx: Data<WorkerQueueSender>,
) -> actix_web::Result<impl Responder> {
    let (response, mut handler) = session::handle(&req, body)?;

    spawn(async move {
        let mut worker_pid: Option<u32> = None;
        let mut pending = PendingReplies::new();

        loop {
            let result = tokio::select! {
                msg = handler.next() => match msg {
                    WebSocketMessage::Binary(bytes) => {
                        debug!("received binary message");
                        handle_message(&bytes, &mut worker_pid, &worker_queue_tx, &pending).await
                    }
                    WebSocketMessage::Continue => continue,
                    _ => break,
                },
                Some(reply) = pending.next() => {
                    send_reply(handler.session(), reply).await.map(|_| false)
                }
            };

            match result {
                Ok(true) => break,
                Ok(false) => {}
                Err(e) => {
                    let session = handler.session();
                    let _ = session
                        .text("internal server error")
                        .await
                        .inspect_err(|e| error!("{e}"));
                    error!("handling message error. {e}");
                    handler.error();
                    break;
                }
            }
        }

        // The worker exits once the connection is closed, and the dequeue waits for its exit.
        handler.cleanup().await;

        if let Some(pid) = worker_pid {
            debug!("dequeue of worker with pid: {}", pid);
            let _ = worker_queue_tx
                .dequeue(pid)
                .await
                .inspect_err(|e| error!("{e}"));
        }
    });

    Ok(response)
}
