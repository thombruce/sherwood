// The site's session store, but saving only a session that's there. The
// store's own save is an upsert, and sessions are saved on every request (to
// keep 30 days of inactivity), so a request still running when its session
// was deleted (a logout, a new id at login) would write it back, signed in:
// a stolen cookie would outlive Log out.
// ponytail: load, then save: a delete landing between the two (microseconds,
// not a whole request) can still be undone, and a signed-in request costs a
// round trip more (four: the session, the account, this load, the save,
// assets included). An update-only save in the store (`UPDATE … WHERE id`)
// closes the window and saves the trip, if a site ever needs that.
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tower_sessions::ExpiredDeletion;
use tower_sessions::session::{Id, Record};
use tower_sessions::session_store::{self, SessionStore};

#[derive(Clone, Debug)]
pub struct UpdateOnly<Ss> {
    store: Ss,
}

impl<Ss> UpdateOnly<Ss> {
    pub const fn new(store: Ss) -> Self {
        Self { store }
    }
}

#[async_trait]
impl<Ss: SessionStore> SessionStore for UpdateOnly<Ss> {
    async fn create(&self, record: &mut Record) -> session_store::Result<()> {
        self.store.create(record).await
    }

    async fn save(&self, record: &Record) -> session_store::Result<()> {
        if self.store.load(&record.id).await?.is_some() {
            self.store.save(record).await?;
        }
        Ok(())
    }

    async fn load(&self, id: &Id) -> session_store::Result<Option<Record>> {
        self.store.load(id).await
    }

    async fn delete(&self, id: &Id) -> session_store::Result<()> {
        self.store.delete(id).await
    }
}

// What `serve` runs: expired sessions swept hourly; a failed sweep is
// logged and the next tried (they're never honoured once expired either
// way).
pub type Sweep = Arc<dyn Fn() -> tokio::task::JoinHandle<()> + Send + Sync>;

pub fn sweeper<Ss: ExpiredDeletion + Clone>(store: Ss) -> Sweep {
    Arc::new(move || {
        let store = store.clone();
        tokio::spawn(async move {
            let mut hourly = tokio::time::interval(Duration::from_hours(1));
            loop {
                hourly.tick().await;
                if let Err(err) = store.delete_expired().await {
                    tracing::warn!("sweeping expired sessions: {err}");
                }
            }
        })
    })
}
