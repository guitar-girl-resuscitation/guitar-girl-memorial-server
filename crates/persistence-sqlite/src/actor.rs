use std::{
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    thread::JoinHandle,
};

use tokio::sync::oneshot;

use crate::{Database, StoreError};

type Job = Box<dyn FnOnce(&mut Database) + Send + 'static>;

/// Owns the sole read-write SQLite connection on a dedicated thread.
///
/// Android's server runtime can have multiple async request tasks, but every
/// database operation is serialized here. This also keeps rusqlite and its
/// transaction objects out of async task lifetimes.
#[derive(Clone)]
pub struct DatabaseActor {
    inner: Arc<ActorInner>,
    production: Option<Arc<ggfm_domain::Production>>,
}

struct ActorInner {
    sender: Mutex<Option<mpsc::Sender<Job>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for ActorInner {
    fn drop(&mut self) {
        self.sender.get_mut().unwrap().take();
        if let Some(thread) = self.thread.get_mut().unwrap().take() {
            let _ = thread.join();
        }
    }
}

impl DatabaseActor {
    /// Attach a snapshot only to jobs dispatched by this request's actor clone.
    pub fn with_production(mut self, snapshot: ggfm_domain::Production) -> Self {
        self.production = Some(Arc::new(snapshot));
        self
    }

    pub fn open(path: PathBuf) -> Result<Self, StoreError> {
        let (sender, receiver) = mpsc::channel::<Job>();
        let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("ggfm-sqlite-writer".into())
            .spawn(move || match Database::open(&path) {
                Ok(mut database) => {
                    let _ = ready_sender.send(Ok(()));
                    while let Ok(job) = receiver.recv() {
                        job(&mut database);
                    }
                }
                Err(error) => {
                    let _ = ready_sender.send(Err(error));
                }
            })
            .map_err(|error| StoreError::ActorUnavailable(error.to_string()))?;
        ready_receiver
            .recv()
            .map_err(|error| StoreError::ActorUnavailable(error.to_string()))??;
        Ok(Self {
            production: None,
            inner: Arc::new(ActorInner {
                sender: Mutex::new(Some(sender)),
                thread: Mutex::new(Some(thread)),
            }),
        })
    }

    pub async fn execute<T, F>(&self, operation: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Database) -> Result<T, StoreError> + Send + 'static,
    {
        let (reply_sender, reply_receiver) = oneshot::channel();
        let production = self.production.clone();
        self.inner
            .sender
            .lock()
            .unwrap()
            .as_ref()
            .ok_or_else(|| StoreError::ActorUnavailable("writer thread stopped".into()))?
            .send(Box::new(move |database| {
                database.production = production;
                let result = operation(database);
                database.production = None;
                let _ = reply_sender.send(result);
            }))
            .map_err(|_| StoreError::ActorUnavailable("writer thread stopped".into()))?;
        reply_receiver
            .await
            .map_err(|_| StoreError::ActorUnavailable("writer reply was dropped".into()))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ggfm_domain::CurrencyKind;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[tokio::test]
    async fn live_production_is_request_scoped_and_survives_reopen_without_user_save() {
        use ggfm_domain::{DeviceClock, Production, Reward};
        let path = std::env::temp_dir().join(format!(
            "ggfm-production-{}.sqlite",
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let actor = DatabaseActor::open(path.clone()).unwrap();
        let (login, other) = actor.execute(|db| {
            db.ensure_default_slot(100)?;
            let other = db.create_slot("Other", 101)?;
            Ok((db.begin_login(b"production", DeviceClock::new(102, 0).unwrap())?, other.usn))
        }).await.unwrap();
        let usn = login.identity.usn;
        let cases = [
            (CurrencyKind::Ch1Like, "12,30,0,0", 42000.0),
            (CurrencyKind::Ch2Like, "0,0,321,0", 321000.0),
            (CurrencyKind::Ch2Note, "0,0,0,654", 654000.0),
        ];
        for (i, (currency, rates, _)) in cases.into_iter().enumerate() {
            let post = actor.execute(move |db| {
                assert!(db.production.is_none());
                db.queue_generated_mail(usn, "memorial.currency.subject", "memorial.currency.body",
                    &Reward::Currency { currency, amount: 1000.0 }, 103)
            }).await.unwrap();
            let claim = crate::RpcMutation {
                nonce: login.nonce, identity: login.identity.clone(), request_seq: i as i64 + 1,
                rpc: "providePost".into(), idempotency_key: format!("mail:{i}"), committed_at: 104,
            };
            for (snapshot, replay) in [(rates,false), ("999,999,999,999",true)] {
                let request = actor.clone().with_production(Production::parse(snapshot).unwrap());
                let mutation = claim.clone();
                let grant = request.execute(move |db| db.claim_mail_rpc(&mutation,post)).await.unwrap();
                assert_eq!(grant.is_none(), replay);
            }
        }
        drop(actor);
        let db = Database::open(&path).unwrap();
        for (currency,_,expected) in cases {
            assert_eq!(db.currency(usn,currency).unwrap(), expected);
            assert_eq!(db.currency(other,currency).unwrap(), 0.0);
        }
        drop(db);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn serializes_operations_on_one_connection() {
        let path = std::env::temp_dir().join(format!(
            "ggfm-actor-{}.sqlite",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let actor = DatabaseActor::open(path.clone()).unwrap();
        let identity = actor
            .execute(|database| database.create_slot("One", 100))
            .await
            .unwrap();
        let usn = identity.usn;
        actor
            .execute(move |database| {
                database.grant_currency(usn, CurrencyKind::Candy, 3.0, "actor", 101)
            })
            .await
            .unwrap();
        assert_eq!(
            actor
                .execute(move |database| database.currency(usn, CurrencyKind::Candy))
                .await
                .unwrap(),
            3.0
        );
        drop(actor);
        std::fs::remove_file(path).unwrap();
    }
}
