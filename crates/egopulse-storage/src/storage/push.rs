//! Web Push subscriptions and VAPID key persistence.

use std::fmt;

use rusqlite::{OptionalExtension, TransactionBehavior, params};

use egopulse_core::conversation::NotificationKind;
use egopulse_core::error::StorageError;

use super::Database;

const SUBSCRIPTION_COLUMNS: &str = "id, endpoint, p256dh, auth, notify_turn_completed, notify_turn_failed, notify_pulse, show_preview";

/// Settings of one push subscription, safe to expose outside storage.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PushSubscriptionSettings {
    pub id: String,
    pub notify_turn_completed: bool,
    pub notify_turn_failed: bool,
    pub notify_pulse: bool,
    pub show_preview: bool,
}

/// Partial update of [`PushSubscriptionSettings`]. Omitted fields keep their
/// stored value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushSubscriptionSettingsPatch {
    pub notify_turn_completed: Option<bool>,
    pub notify_turn_failed: Option<bool>,
    pub notify_pulse: Option<bool>,
    pub show_preview: Option<bool>,
}

/// A stored push subscription including its delivery secrets.
#[derive(Clone, PartialEq, Eq)]
pub struct PushSubscription {
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    pub settings: PushSubscriptionSettings,
}

impl fmt::Debug for PushSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PushSubscription")
            .field("id", &self.settings.id)
            .field("endpoint", &"<redacted>")
            .field("p256dh", &"<redacted>")
            .field("auth", &"<redacted>")
            .field("settings", &self.settings)
            .finish()
    }
}

/// VAPID signing key pair material in its serialized text form.
#[derive(Clone, PartialEq, Eq)]
pub struct VapidKeys {
    pub public_key: String,
    pub private_key: String,
}

impl fmt::Debug for VapidKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VapidKeys")
            .field("public_key", &self.public_key)
            .field("private_key", &"<redacted>")
            .finish()
    }
}

fn row_to_settings(row: &rusqlite::Row<'_>) -> rusqlite::Result<PushSubscriptionSettings> {
    Ok(PushSubscriptionSettings {
        id: row.get("id")?,
        notify_turn_completed: row.get("notify_turn_completed")?,
        notify_turn_failed: row.get("notify_turn_failed")?,
        notify_pulse: row.get("notify_pulse")?,
        show_preview: row.get("show_preview")?,
    })
}

fn row_to_subscription(row: &rusqlite::Row<'_>) -> rusqlite::Result<PushSubscription> {
    Ok(PushSubscription {
        settings: row_to_settings(row)?,
        endpoint: row.get("endpoint")?,
        p256dh: row.get("p256dh")?,
        auth: row.get("auth")?,
    })
}

fn read_settings_locked(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
) -> Result<PushSubscriptionSettings, StorageError> {
    tx.query_row(
        "SELECT id, notify_turn_completed, notify_turn_failed, notify_pulse, show_preview
         FROM push_subscriptions WHERE id = ?1",
        params![id],
        row_to_settings,
    )
    .map_err(Into::into)
}

fn read_vapid_keys(handle: &rusqlite::Connection) -> Result<Option<VapidKeys>, StorageError> {
    let keys = handle
        .query_row(
            "SELECT public_key, private_key FROM vapid_keys WHERE id = 1",
            [],
            |row| {
                Ok(VapidKeys {
                    public_key: row.get(0)?,
                    private_key: row.get(1)?,
                })
            },
        )
        .optional()?;
    Ok(keys)
}

impl Database {
    /// Registers a push subscription for `endpoint`, or refreshes its key
    /// material and user agent when the endpoint is already registered.
    ///
    /// A new subscription starts with every notification kind enabled and
    /// previews disabled. An existing subscription keeps its id and settings.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the database transaction fails.
    pub fn register_push_subscription(
        &self,
        endpoint: &str,
        p256dh: &str,
        auth: &str,
        user_agent: &str,
    ) -> Result<PushSubscriptionSettings, StorageError> {
        let mut conn = self.get_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = chrono::Utc::now().to_rfc3339();
        let existing_id: Option<String> = tx
            .query_row(
                "SELECT id FROM push_subscriptions WHERE endpoint = ?1",
                params![endpoint],
                |row| row.get(0),
            )
            .optional()?;
        let id = match existing_id {
            Some(id) => {
                tx.execute(
                    "UPDATE push_subscriptions
                     SET p256dh = ?2,
                         auth = ?3,
                         user_agent = ?4,
                         updated_at = ?5
                     WHERE id = ?1",
                    params![&id, p256dh, auth, user_agent, &now],
                )?;
                id
            }
            None => {
                let id = uuid::Uuid::new_v4().to_string();
                tx.execute(
                    "INSERT INTO push_subscriptions
                         (id, endpoint, p256dh, auth, user_agent,
                          notify_turn_completed, notify_turn_failed, notify_pulse,
                          show_preview, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, 1, 1, 1, 0, ?6, ?6)",
                    params![&id, endpoint, p256dh, auth, user_agent, &now],
                )?;
                id
            }
        };
        let settings = read_settings_locked(&tx, &id)?;
        tx.commit()?;
        Ok(settings)
    }

    /// Synchronizes an existing subscription's endpoint and key material while
    /// keeping its id and settings.
    ///
    /// If another subscription already owns the new endpoint, that other record
    /// is removed in the same transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NotFound`] when `id` does not exist, or another
    /// [`StorageError`] if the transaction fails.
    pub fn sync_push_subscription(
        &self,
        id: &str,
        endpoint: &str,
        p256dh: &str,
        auth: &str,
    ) -> Result<PushSubscriptionSettings, StorageError> {
        let mut conn = self.get_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM push_subscriptions WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Err(StorageError::NotFound(format!("push_subscription:{id}")));
        }
        let now = chrono::Utc::now().to_rfc3339();
        tx.execute(
            "DELETE FROM push_subscriptions WHERE endpoint = ?1 AND id <> ?2",
            params![endpoint, id],
        )?;
        tx.execute(
            "UPDATE push_subscriptions
             SET endpoint = ?2,
                 p256dh = ?3,
                 auth = ?4,
                 updated_at = ?5
             WHERE id = ?1",
            params![id, endpoint, p256dh, auth, &now],
        )?;
        let settings = read_settings_locked(&tx, id)?;
        tx.commit()?;
        Ok(settings)
    }

    /// Updates the notification and preview settings of a subscription.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NotFound`] when `id` does not exist, or another
    /// [`StorageError`] if the transaction fails.
    pub fn update_push_subscription_settings(
        &self,
        id: &str,
        patch: PushSubscriptionSettingsPatch,
    ) -> Result<PushSubscriptionSettings, StorageError> {
        let mut conn = self.get_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = chrono::Utc::now().to_rfc3339();
        let changed = tx.execute(
            "UPDATE push_subscriptions
             SET notify_turn_completed = COALESCE(?2, notify_turn_completed),
                 notify_turn_failed = COALESCE(?3, notify_turn_failed),
                 notify_pulse = COALESCE(?4, notify_pulse),
                 show_preview = COALESCE(?5, show_preview),
                 updated_at = ?6
             WHERE id = ?1",
            params![
                id,
                patch.notify_turn_completed,
                patch.notify_turn_failed,
                patch.notify_pulse,
                patch.show_preview,
                &now
            ],
        )?;
        if changed == 0 {
            return Err(StorageError::NotFound(format!("push_subscription:{id}")));
        }
        let settings = read_settings_locked(&tx, id)?;
        tx.commit()?;
        Ok(settings)
    }

    /// Deletes one subscription by id. Missing ids are ignored.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the database write fails.
    pub fn delete_push_subscription(&self, id: &str) -> Result<(), StorageError> {
        let conn = self.get_conn()?;
        conn.execute("DELETE FROM push_subscriptions WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Deletes one subscription only when its stored endpoint still equals
    /// `endpoint`, so a delivery failure for an old endpoint cannot remove a
    /// subscription that was updated while the send was in flight.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the database write fails.
    pub fn delete_push_subscription_for_endpoint(
        &self,
        id: &str,
        endpoint: &str,
    ) -> Result<bool, StorageError> {
        let conn = self.get_conn()?;
        let deleted = conn.execute(
            "DELETE FROM push_subscriptions WHERE id = ?1 AND endpoint = ?2",
            params![id, endpoint],
        )?;
        Ok(deleted > 0)
    }

    /// Deletes every push subscription.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the database write fails.
    pub fn delete_all_push_subscriptions(&self) -> Result<(), StorageError> {
        let conn = self.get_conn()?;
        conn.execute("DELETE FROM push_subscriptions", [])?;
        Ok(())
    }

    /// Loads one subscription by id.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the database read fails.
    pub fn get_push_subscription(
        &self,
        id: &str,
    ) -> Result<Option<PushSubscription>, StorageError> {
        let conn = self.get_conn()?;
        let subscription = conn
            .query_row(
                &format!("SELECT {SUBSCRIPTION_COLUMNS} FROM push_subscriptions WHERE id = ?1"),
                params![id],
                row_to_subscription,
            )
            .optional()?;
        Ok(subscription)
    }

    /// Lists subscriptions whose setting for `kind` is enabled.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the database read fails.
    pub fn list_push_subscriptions_for_kind(
        &self,
        kind: NotificationKind,
    ) -> Result<Vec<PushSubscription>, StorageError> {
        let column = match kind {
            NotificationKind::TurnCompleted => "notify_turn_completed",
            NotificationKind::TurnFailed => "notify_turn_failed",
            NotificationKind::PulseNotify => "notify_pulse",
        };
        let conn = self.get_conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {SUBSCRIPTION_COLUMNS}
             FROM push_subscriptions
             WHERE {column} = 1
             ORDER BY created_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map([], row_to_subscription)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Reads the stored VAPID key pair. Returns `None` when none was generated.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if the database read fails.
    pub fn get_vapid_keys(&self) -> Result<Option<VapidKeys>, StorageError> {
        let conn = self.get_conn()?;
        read_vapid_keys(&conn)
    }

    /// Returns the stored VAPID key pair, generating and storing one with
    /// `generate` when none exists.
    ///
    /// Generation runs inside an immediate transaction together with deleting
    /// all existing subscriptions, so concurrent callers observe the same key
    /// pair and all subscriptions from the previous key generation are gone.
    ///
    /// # Errors
    ///
    /// Returns a [`StorageError`] if the database transaction fails.
    pub fn ensure_vapid_keys<F>(&self, generate: F) -> Result<VapidKeys, StorageError>
    where
        F: FnOnce() -> VapidKeys,
    {
        let mut conn = self.get_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(keys) = read_vapid_keys(&tx)? {
            tx.commit()?;
            return Ok(keys);
        }
        let keys = generate();
        tx.execute("DELETE FROM push_subscriptions", [])?;
        let now = chrono::Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO vapid_keys (id, private_key, public_key, created_at)
             VALUES (1, ?1, ?2, ?3)",
            params![&keys.private_key, &keys.public_key, &now],
        )?;
        tx.commit()?;
        Ok(keys)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    use super::*;

    fn test_db() -> (Database, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = crate::test_support::open_database(&dir.path().join("egopulse.db"))
            .expect("open database");
        (db, dir)
    }

    #[test]
    fn register_creates_defaults_and_upsert_preserves_id_and_settings() {
        // Arrange
        let (db, _dir) = test_db();
        let first = db
            .register_push_subscription(
                "https://push.example/a",
                "p256dh-old",
                "auth-old",
                "old-agent",
            )
            .expect("register first");
        assert!(first.notify_turn_completed);
        assert!(first.notify_turn_failed);
        assert!(first.notify_pulse);
        assert!(!first.show_preview);
        let updated = db
            .update_push_subscription_settings(
                &first.id,
                PushSubscriptionSettingsPatch {
                    notify_pulse: Some(false),
                    show_preview: Some(true),
                    ..Default::default()
                },
            )
            .expect("update settings");

        // Act
        let second = db
            .register_push_subscription(
                "https://push.example/a",
                "p256dh-new",
                "auth-new",
                "new-agent",
            )
            .expect("register again");

        // Assert
        assert_eq!(second.id, first.id);
        assert_eq!(second, updated);
        let stored = db
            .get_push_subscription(&first.id)
            .expect("get")
            .expect("exists");
        assert_eq!(stored.endpoint, "https://push.example/a");
        assert_eq!(stored.p256dh, "p256dh-new");
        assert_eq!(stored.auth, "auth-new");
        let user_agent: String = crate::test_support::connection(&db)
            .expect("conn")
            .query_row(
                "SELECT user_agent FROM push_subscriptions WHERE id = ?1",
                params![&first.id],
                |row| row.get(0),
            )
            .expect("user_agent");
        assert_eq!(user_agent, "new-agent");
        assert_eq!(
            db.list_push_subscriptions_for_kind(NotificationKind::TurnCompleted)
                .expect("list")
                .len(),
            1
        );
    }

    #[test]
    fn setting_updates_preserve_omitted_fields_and_reject_missing_ids() {
        // Arrange
        let (db, _dir) = test_db();
        let settings = db
            .register_push_subscription("https://push.example/settings", "key", "auth", "agent")
            .expect("register");

        // Act
        let updated = db
            .update_push_subscription_settings(
                &settings.id,
                PushSubscriptionSettingsPatch {
                    notify_turn_completed: Some(false),
                    ..Default::default()
                },
            )
            .expect("partial update");

        // Assert
        assert!(!updated.notify_turn_completed);
        assert!(updated.notify_turn_failed);
        assert!(updated.notify_pulse);
        assert!(!updated.show_preview);
        let missing = db
            .update_push_subscription_settings("missing", PushSubscriptionSettingsPatch::default())
            .expect_err("missing id");
        assert!(matches!(missing, StorageError::NotFound(_)));
    }

    #[test]
    fn sync_update_preserves_settings_and_removes_conflicting_endpoint() {
        // Arrange
        let (db, _dir) = test_db();
        let first = db
            .register_push_subscription("https://push.example/first", "key-1", "auth-1", "agent")
            .expect("register first");
        db.update_push_subscription_settings(
            &first.id,
            PushSubscriptionSettingsPatch {
                notify_turn_failed: Some(false),
                show_preview: Some(true),
                ..Default::default()
            },
        )
        .expect("update settings");
        let second = db
            .register_push_subscription("https://push.example/second", "key-2", "auth-2", "agent")
            .expect("register second");

        // Act
        let synced = db
            .sync_push_subscription(
                &first.id,
                "https://push.example/second",
                "key-1-new",
                "auth-1-new",
            )
            .expect("sync");

        // Assert
        assert_eq!(synced.id, first.id);
        assert!(!synced.notify_turn_failed);
        assert!(synced.show_preview);
        assert!(
            db.get_push_subscription(&second.id)
                .expect("get second")
                .is_none()
        );
        let stored = db
            .get_push_subscription(&first.id)
            .expect("get first")
            .expect("exists");
        assert_eq!(stored.endpoint, "https://push.example/second");
        assert_eq!(stored.p256dh, "key-1-new");
        assert_eq!(stored.auth, "auth-1-new");
    }

    #[test]
    fn sync_update_missing_id_does_not_remove_existing_endpoint_owner() {
        // Arrange
        let (db, _dir) = test_db();
        let existing = db
            .register_push_subscription("https://push.example/owner", "key", "auth", "agent")
            .expect("register");

        // Act
        let error = db
            .sync_push_subscription(
                "missing",
                "https://push.example/owner",
                "other-key",
                "other-auth",
            )
            .expect_err("missing id");

        // Assert
        assert!(matches!(error, StorageError::NotFound(_)));
        let stored = db
            .get_push_subscription(&existing.id)
            .expect("get")
            .expect("still exists");
        assert_eq!(stored.endpoint, "https://push.example/owner");
        assert_eq!(stored.p256dh, "key");
    }

    #[test]
    fn list_for_kind_returns_only_enabled_subscriptions() {
        // Arrange
        let (db, _dir) = test_db();
        let all = db
            .register_push_subscription("https://push.example/all", "key-1", "auth-1", "agent")
            .expect("register all");
        let partial = db
            .register_push_subscription("https://push.example/partial", "key-2", "auth-2", "agent")
            .expect("register partial");
        db.update_push_subscription_settings(
            &partial.id,
            PushSubscriptionSettingsPatch {
                notify_turn_completed: Some(false),
                notify_turn_failed: Some(true),
                notify_pulse: Some(false),
                show_preview: None,
            },
        )
        .expect("update settings");

        // Act
        let completed = db
            .list_push_subscriptions_for_kind(NotificationKind::TurnCompleted)
            .expect("completed");
        let failed = db
            .list_push_subscriptions_for_kind(NotificationKind::TurnFailed)
            .expect("failed");
        let pulse = db
            .list_push_subscriptions_for_kind(NotificationKind::PulseNotify)
            .expect("pulse");

        // Assert
        assert_eq!(
            completed
                .iter()
                .map(|s| s.settings.id.as_str())
                .collect::<Vec<_>>(),
            vec![all.id.as_str()]
        );
        assert_eq!(
            failed
                .iter()
                .map(|s| s.settings.id.as_str())
                .collect::<Vec<_>>(),
            vec![all.id.as_str(), partial.id.as_str()]
        );
        assert_eq!(
            pulse
                .iter()
                .map(|s| s.settings.id.as_str())
                .collect::<Vec<_>>(),
            vec![all.id.as_str()]
        );
    }

    #[test]
    fn deletes_are_idempotent_and_delete_all_removes_every_subscription() {
        // Arrange
        let (db, _dir) = test_db();
        let first = db
            .register_push_subscription("https://push.example/one", "key-1", "auth-1", "agent")
            .expect("register one");
        let second = db
            .register_push_subscription("https://push.example/two", "key-2", "auth-2", "agent")
            .expect("register two");

        // Act
        db.delete_push_subscription(&first.id)
            .expect("delete first");
        db.delete_push_subscription(&first.id)
            .expect("delete first again");
        db.delete_all_push_subscriptions().expect("delete all");

        // Assert
        assert!(
            db.get_push_subscription(&first.id)
                .expect("get first")
                .is_none()
        );
        assert!(
            db.get_push_subscription(&second.id)
                .expect("get second")
                .is_none()
        );
        assert!(
            db.list_push_subscriptions_for_kind(NotificationKind::TurnCompleted)
                .expect("list")
                .is_empty()
        );
    }

    #[test]
    fn delete_for_endpoint_keeps_subscription_updated_while_sending() {
        // Arrange
        let (db, _dir) = test_db();
        let created = db
            .register_push_subscription("https://push.example/old", "key", "auth", "agent")
            .expect("register");
        db.sync_push_subscription(
            &created.id,
            "https://push.example/new",
            "key-new",
            "auth-new",
        )
        .expect("sync");

        // Act: a gone response for the old endpoint must not delete the row.
        let stale_deleted = db
            .delete_push_subscription_for_endpoint(&created.id, "https://push.example/old")
            .expect("delete stale");
        let current_deleted = db
            .delete_push_subscription_for_endpoint(&created.id, "https://push.example/new")
            .expect("delete current");
        let repeat_deleted = db
            .delete_push_subscription_for_endpoint(&created.id, "https://push.example/new")
            .expect("delete repeated");

        // Assert
        assert!(!stale_deleted);
        assert!(current_deleted);
        assert!(!repeat_deleted);
        assert!(
            db.get_push_subscription(&created.id)
                .expect("get")
                .is_none()
        );
    }

    #[test]
    fn ensure_vapid_keys_generates_once_and_deletes_subscriptions() {
        // Arrange
        let (db, _dir) = test_db();
        db.register_push_subscription("https://push.example/old", "key", "auth", "agent")
            .expect("register");
        let calls = AtomicUsize::new(0);

        // Act
        let generated = db
            .ensure_vapid_keys(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                VapidKeys {
                    public_key: "public-1".to_string(),
                    private_key: "private-1".to_string(),
                }
            })
            .expect("generate");
        let reused = db
            .ensure_vapid_keys(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                VapidKeys {
                    public_key: "public-2".to_string(),
                    private_key: "private-2".to_string(),
                }
            })
            .expect("reuse");

        // Assert
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(generated, reused);
        assert_eq!(db.get_vapid_keys().expect("get keys"), Some(generated));
        assert!(
            db.list_push_subscriptions_for_kind(NotificationKind::TurnCompleted)
                .expect("list")
                .is_empty()
        );
    }

    #[test]
    fn concurrent_ensure_vapid_keys_share_one_generated_key() {
        // Arrange
        let (db, _dir) = test_db();
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Barrier::new(4);

        // Act
        let results: Vec<VapidKeys> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    let calls = Arc::clone(&calls);
                    let barrier = &barrier;
                    let db = &db;
                    scope.spawn(move || {
                        barrier.wait();
                        db.ensure_vapid_keys(|| {
                            let call = calls.fetch_add(1, Ordering::SeqCst);
                            VapidKeys {
                                public_key: format!("public-{call}"),
                                private_key: format!("private-{call}"),
                            }
                        })
                        .expect("ensure keys")
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("join"))
                .collect()
        });

        // Assert
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(results.iter().all(|keys| keys == &results[0]));
    }

    #[test]
    fn debug_output_redacts_push_secrets() {
        // Arrange
        let subscription = PushSubscription {
            endpoint: "https://push.example/secret-endpoint".to_string(),
            p256dh: "secret-p256dh".to_string(),
            auth: "secret-auth".to_string(),
            settings: PushSubscriptionSettings {
                id: "sub-id".to_string(),
                notify_turn_completed: true,
                notify_turn_failed: true,
                notify_pulse: true,
                show_preview: false,
            },
        };
        let keys = VapidKeys {
            public_key: "public-key".to_string(),
            private_key: "secret-private-key".to_string(),
        };

        // Act
        let subscription_debug = format!("{subscription:?}");
        let keys_debug = format!("{keys:?}");

        // Assert
        assert!(!subscription_debug.contains("secret-endpoint"));
        assert!(!subscription_debug.contains("secret-p256dh"));
        assert!(!subscription_debug.contains("secret-auth"));
        assert!(subscription_debug.contains("sub-id"));
        assert!(!keys_debug.contains("secret-private-key"));
        assert!(keys_debug.contains("public-key"));
    }
}
