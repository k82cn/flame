/*
Copyright 2026 The Flame Authors.
Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

use super::*;
use common::apis::{ExecutorState, Node, NodeState, SessionAttributes, SessionState, VolumeMount};
use common::ctx::FlameClusterContext;
use csi::ProvisionedVolume;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use stdng::lock_ptr;

#[derive(Default)]
struct Backend {
    handles: Mutex<HashMap<String, String>>,
    creates: AtomicUsize,
    deletes: AtomicUsize,
    lose_create: AtomicBool,
    lose_delete: AtomicBool,
}

#[async_trait::async_trait]
impl Controller for Backend {
    async fn identity(&self) -> Result<String, FlameError> {
        Ok("nfs.csi.k8s.io".into())
    }
    async fn provision(&self, volume: &Volume) -> Result<ProvisionedVolume, FlameError> {
        assert_eq!(volume.driver_name.as_deref(), Some("nfs.csi.k8s.io"));
        self.creates.fetch_add(1, Ordering::SeqCst);
        let handle = self
            .handles
            .lock()
            .unwrap()
            .entry(volume.id.clone())
            .or_insert_with(|| format!("handle-{}", volume.id))
            .clone();
        if self.lose_create.swap(false, Ordering::SeqCst) {
            return Err(FlameError::Network("lost CreateVolume response".into()));
        }
        Ok(ProvisionedVolume {
            driver_name: "nfs.csi.k8s.io".into(),
            volume_handle: handle,
            volume_context: HashMap::from([("opaque".into(), "KeepCase".into())]),
            capacity_bytes: None,
        })
    }
    async fn delete(&self, volume: &Volume) -> Result<(), FlameError> {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        self.handles.lock().unwrap().remove(&volume.id);
        if self.lose_delete.swap(false, Ordering::SeqCst) {
            return Err(FlameError::Network("lost DeleteVolume response".into()));
        }
        Ok(())
    }
}

fn attrs(name: &str) -> VolumeAttributes {
    VolumeAttributes {
        name: name.into(),
        driver: "nfs".into(),
        parameters: HashMap::new(),
        capacity_bytes: None,
        read_only: false,
    }
}

fn mounts() -> HashMap<String, VolumeMount> {
    HashMap::from([(
        "data".into(),
        VolumeMount {
            mount_path: "/Data".into(),
            read_only: false,
        },
    )])
}

fn session(id: &str) -> SessionAttributes {
    SessionAttributes {
        id: id.into(),
        application: "app".into(),
        volumes: mounts(),
        common_data: None,
        min_instances: 0,
        max_instances: None,
        priority: 0,
        resreq: Some(common::apis::ResourceRequirement::default()),
        batch_size: 1,
        tokens: Default::default(),
    }
}

async fn setup(path: &std::path::Path, backend: Arc<Backend>) -> VolumeManager {
    let mut context = FlameClusterContext::default();
    context.cluster.storage = format!("fs://{}", path.display());
    context
        .cluster
        .volumes
        .insert("nfs".into(), "unix:///unused/controller.sock".into());
    let storage = common::storage::new_ptr(&context).await.unwrap();
    storage.load_data().await.unwrap();
    let mut manager = VolumeManager::new(crate::controller::new_ptr(storage));
    manager.drivers.insert("nfs".into(), backend);
    manager
}

#[tokio::test]
async fn create_accepts_intent_and_retries_keep_uuid_after_lost_reply_and_restart() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    backend.lose_create.store(true, Ordering::SeqCst);
    let manager = setup(directory.path(), backend.clone()).await;
    let accepted = manager.create(attrs("DATA")).await.unwrap();
    assert_eq!(accepted.state, VolumeState::Provisioning);
    assert_eq!(backend.creates.load(Ordering::SeqCst), 0);
    manager.reconcile_once().await.unwrap();
    let pending = manager.get("Data").await.unwrap();
    assert_eq!(pending.id, accepted.id);
    assert_eq!(pending.state, VolumeState::Provisioning);
    assert_eq!(pending.driver_name.as_deref(), Some("nfs.csi.k8s.io"));
    assert_eq!(pending.events.len(), 1);
    assert_eq!(pending.events[0].code, 2001);
    assert_eq!(backend.handles.lock().unwrap().len(), 1);
    let recovered = setup(directory.path(), backend.clone()).await;
    recovered.reconcile_once().await.unwrap();
    let ready = recovered.get("DATA").await.unwrap();
    assert_eq!(ready.id, accepted.id);
    assert_eq!(ready.state, VolumeState::Ready);
    assert_eq!(ready.events.len(), 1);
    assert_eq!(ready.volume_context["opaque"], "KeepCase");
    assert_eq!(recovered.create(attrs("Data")).await.unwrap().id, ready.id);
    let mut incompatible = attrs("data");
    incompatible.read_only = true;
    assert!(matches!(
        recovered.create(incompatible).await,
        Err(FlameError::AlreadyExist(_))
    ));
    assert_eq!(backend.creates.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn deletion_accepts_intent_and_reconciles_lost_create_and_delete_replies() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    backend.lose_create.store(true, Ordering::SeqCst);
    let manager = setup(directory.path(), backend.clone()).await;
    let original = manager.create(attrs("data")).await.unwrap();
    manager.reconcile_once().await.unwrap();
    backend.lose_delete.store(true, Ordering::SeqCst);
    manager.delete("DATA").await.unwrap();
    assert_eq!(
        manager.get("data").await.unwrap().state,
        VolumeState::Deleting
    );
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 0);
    assert!(manager.create(attrs("data")).await.is_err());
    manager.reconcile_once().await.unwrap();
    assert!(backend.handles.lock().unwrap().is_empty());
    let deleting = manager.get("data").await.unwrap();
    assert_eq!(deleting.id, original.id);
    assert_eq!(deleting.state, VolumeState::Deleting);
    assert!(deleting.volume_handle.is_some());
    assert_eq!(deleting.events.last().unwrap().code, 2002);
    let recovered = setup(directory.path(), backend.clone()).await;
    recovered.reconcile_once().await.unwrap();
    assert!(matches!(
        recovered.get("data").await,
        Err(FlameError::NotFound(_))
    ));
    recovered.delete("data").await.unwrap();
    let replacement = recovered.create(attrs("data")).await.unwrap();
    assert_ne!(replacement.id, original.id);
    assert!(replacement.events.is_empty());
    assert_eq!(replacement.state, VolumeState::Provisioning);
    recovered.reconcile_once().await.unwrap();
    assert_eq!(backend.creates.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn deletion_rejects_live_sessions_and_uncertain_executor_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let manager = setup(directory.path(), backend.clone()).await;
    manager.create(attrs("data")).await.unwrap();
    manager.reconcile_once().await.unwrap();
    let session_id = uuid::Uuid::new_v4().to_string();
    manager
        .storage()
        .create_session(session(&session_id))
        .await
        .unwrap();
    for state in [
        SessionState::Open,
        SessionState::Suspending,
        SessionState::Suspended,
    ] {
        manager
            .storage()
            .update_session_state(session_id.clone(), state)
            .await
            .unwrap();
        assert!(manager.delete("data").await.is_err());
        assert_eq!(manager.get("data").await.unwrap().state, VolumeState::Ready);
    }
    manager
        .storage()
        .register_node(&Node {
            name: "node".into(),
            state: NodeState::Ready,
            ..Default::default()
        })
        .await
        .unwrap();
    let mut executor = manager
        .storage()
        .create_executor("node".into(), session_id.clone())
        .await
        .unwrap();
    executor.volumes = mounts();
    executor.state = ExecutorState::Binding;
    manager.storage().update_executor(&executor).await.unwrap();
    manager.storage().close_session(session_id).await.unwrap();
    assert!(manager.delete("data").await.is_err());
    let recovered = setup(directory.path(), backend.clone()).await;
    let current = recovered
        .storage()
        .get_executor_ptr(executor.id.clone())
        .unwrap();
    assert_eq!(lock_ptr!(current).unwrap().state, ExecutorState::Binding);
    assert_eq!(lock_ptr!(current).unwrap().volumes, mounts());
    assert!(recovered
        .storage()
        .delete_executors(&[executor.clone()])
        .await
        .unwrap()
        .is_empty());
    executor.ssn_id = None;
    executor.state = ExecutorState::Released;
    recovered
        .storage()
        .update_executor(&executor)
        .await
        .unwrap();
    assert!(recovered
        .storage()
        .delete_executor(executor.id.clone())
        .await
        .is_err());
    assert!(recovered.delete("data").await.is_err());
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 0);
    executor.volumes.clear();
    recovered
        .storage()
        .update_executor(&executor)
        .await
        .unwrap();
    recovered
        .storage()
        .delete_executor(executor.id)
        .await
        .unwrap();
    recovered.delete("data").await.unwrap();
    assert_eq!(
        recovered.get("data").await.unwrap().state,
        VolumeState::Deleting
    );
    recovered.reconcile_once().await.unwrap();
    assert!(matches!(
        recovered.get("data").await,
        Err(FlameError::NotFound(_))
    ));
}

#[tokio::test]
async fn concurrent_aliases_reserve_one_pointer_without_calling_csi() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let manager = setup(directory.path(), backend.clone()).await;
    let (left, right, other) = tokio::join!(
        manager.create(attrs("Data")),
        manager.create(attrs("DATA")),
        manager.create(attrs("other"))
    );
    assert_eq!(left.unwrap().id, right.unwrap().id);
    assert_eq!(other.unwrap().name(), "other");
    assert_eq!(backend.creates.load(Ordering::SeqCst), 0);
    assert!(Arc::ptr_eq(
        &manager.storage().get_volume_ptr("Data").await.unwrap(),
        &manager.storage().get_volume_ptr("DATA").await.unwrap()
    ));
    manager.reconcile_once().await.unwrap();
    assert_eq!(backend.creates.load(Ordering::SeqCst), 2);
    assert_eq!(manager.list(None).await.unwrap().len(), 2);
}

#[tokio::test]
async fn invalid_requests_fail_before_backend_calls() {
    let backend = Arc::new(Backend::default());
    let directory = tempfile::tempdir().unwrap();
    let manager = setup(directory.path(), backend.clone()).await;
    let mut unknown = attrs("bad");
    unknown.driver = "unknown".into();
    assert!(manager.create(unknown).await.is_err());
    for capacity in [0, i64::MAX as u64 + 1] {
        let mut invalid = attrs("bad");
        invalid.capacity_bytes = Some(capacity);
        assert!(manager.create(invalid).await.is_err());
    }
    assert!(manager.list(None).await.unwrap().is_empty());
    assert_eq!(backend.creates.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn none_storage_supports_volume_lifecycle_without_restart_recovery() {
    let backend = Arc::new(Backend::default());
    let mut context = FlameClusterContext::default();
    context.cluster.storage = "none".into();
    let mut volatile = VolumeManager::new(crate::controller::new_ptr(
        common::storage::new_ptr(&context).await.unwrap(),
    ));
    volatile.drivers.insert("nfs".into(), backend.clone());
    let original = volatile.create(attrs("data")).await.unwrap();
    assert_eq!(backend.creates.load(Ordering::SeqCst), 0);
    volatile.reconcile_once().await.unwrap();
    let ready = volatile.get("data").await.unwrap();
    assert_eq!(ready.id, original.id);
    assert_eq!(ready.state, VolumeState::Ready);
    assert_eq!(volatile.list(None).await.unwrap().len(), 1);
    assert_eq!(backend.creates.load(Ordering::SeqCst), 1);

    let restarted = VolumeManager::new(crate::controller::new_ptr(
        common::storage::new_ptr(&context).await.unwrap(),
    ));
    assert!(restarted.list(None).await.unwrap().is_empty());
    // A new process forgets intent, not the external CSI resource.
    assert!(backend.handles.lock().unwrap().contains_key(&original.id));

    volatile.delete("data").await.unwrap();
    volatile.reconcile_once().await.unwrap();
    assert!(volatile.list(None).await.unwrap().is_empty());
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 1);
    assert!(backend.handles.lock().unwrap().is_empty());
}

#[tokio::test]
async fn deletion_rechecks_sessions_added_after_the_request_before_backend_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let manager = setup(directory.path(), backend.clone()).await;
    manager.create(attrs("data")).await.unwrap();
    manager.reconcile_once().await.unwrap();
    manager.delete("data").await.unwrap();
    // Storage persists references; the scheduler decides whether they can run.
    let id = uuid::Uuid::new_v4().to_string();
    manager
        .storage()
        .create_session(session(&id))
        .await
        .unwrap();
    manager.reconcile_once().await.unwrap();
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 0);
    assert_eq!(
        manager.get("data").await.unwrap().state,
        VolumeState::Deleting
    );
    manager.storage().close_session(id).await.unwrap();
    manager.reconcile_once().await.unwrap();
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 1);
    assert!(matches!(
        manager.get("data").await,
        Err(FlameError::NotFound(_))
    ));
}

#[tokio::test]
async fn deletion_is_rejected_if_any_session_still_uses_the_volume() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let manager = setup(directory.path(), backend.clone()).await;
    manager.create(attrs("data")).await.unwrap();
    manager.reconcile_once().await.unwrap();
    let first = uuid::Uuid::new_v4().to_string();
    let second = uuid::Uuid::new_v4().to_string();
    manager
        .storage()
        .create_session(session(&first))
        .await
        .unwrap();
    manager
        .storage()
        .create_session(session(&second))
        .await
        .unwrap();
    manager.storage().close_session(first).await.unwrap();
    assert!(manager.delete("data").await.is_err());
    assert_eq!(manager.get("data").await.unwrap().state, VolumeState::Ready);
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 0);
    manager.storage().close_session(second).await.unwrap();
    manager.delete("data").await.unwrap();
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 0);
    manager.reconcile_once().await.unwrap();
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 1);
}

struct PausingBackend {
    backend: Backend,
    pause: AtomicBool,
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl Controller for PausingBackend {
    async fn identity(&self) -> Result<String, FlameError> {
        self.backend.identity().await
    }
    async fn provision(&self, volume: &Volume) -> Result<ProvisionedVolume, FlameError> {
        let provisioned = self.backend.provision(volume).await?;
        if volume.name() == "slow" && self.pause.swap(false, Ordering::SeqCst) {
            self.started.notify_one();
            self.release.notified().await;
        }
        Ok(provisioned)
    }
    async fn delete(&self, volume: &Volume) -> Result<(), FlameError> {
        self.backend.delete(volume).await
    }
}

async fn pausing_manager(path: &std::path::Path) -> (Arc<VolumeManager>, Arc<PausingBackend>) {
    let mut manager = setup(path, Arc::new(Backend::default())).await;
    let driver = Arc::new(PausingBackend {
        backend: Backend::default(),
        pause: AtomicBool::new(true),
        started: Default::default(),
        release: Default::default(),
    });
    manager.drivers.insert("nfs".into(), driver.clone());
    (Arc::new(manager), driver)
}

#[tokio::test]
async fn delete_during_create_preserves_deleting_and_does_not_block_metadata_or_other_volumes() {
    let directory = tempfile::tempdir().unwrap();
    let (manager, driver) = pausing_manager(directory.path()).await;
    let original = manager.create(attrs("slow")).await.unwrap();
    manager.create(attrs("other")).await.unwrap();
    let worker = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.reconcile_once().await })
    };
    driver.started.notified().await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if manager.get("other").await.unwrap().state == VolumeState::Ready {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(manager.list(None).await.unwrap().len(), 2);
        manager.delete("slow").await.unwrap();
    })
    .await
    .unwrap();
    assert_eq!(
        manager.get("slow").await.unwrap().state,
        VolumeState::Deleting
    );
    driver.release.notify_one();
    worker.await.unwrap().unwrap();
    let deleting = manager.get("slow").await.unwrap();
    assert_eq!(deleting.id, original.id);
    assert_eq!(deleting.state, VolumeState::Deleting);
    assert!(deleting.volume_handle.is_some());
    manager.reconcile_once().await.unwrap();
    assert!(!driver
        .backend
        .handles
        .lock()
        .unwrap()
        .contains_key(&original.id));
    assert_eq!(driver.backend.handles.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cancelled_worker_recovers_backend_before_deleting() {
    let directory = tempfile::tempdir().unwrap();
    let (manager, driver) = pausing_manager(directory.path()).await;
    let original = manager.create(attrs("slow")).await.unwrap();
    let worker = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.reconcile_once().await })
    };
    driver.started.notified().await;
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    manager.delete("slow").await.unwrap();
    manager.reconcile_once().await.unwrap();
    assert!(!driver
        .backend
        .handles
        .lock()
        .unwrap()
        .contains_key(&original.id));
    assert!(matches!(
        manager.get("slow").await,
        Err(FlameError::NotFound(_))
    ));
    assert_eq!(driver.backend.creates.load(Ordering::SeqCst), 2);
}

struct RejectedBackend(Backend);
#[async_trait::async_trait]
impl Controller for RejectedBackend {
    async fn identity(&self) -> Result<String, FlameError> {
        self.0.identity().await
    }
    async fn provision(&self, volume: &Volume) -> Result<ProvisionedVolume, FlameError> {
        self.0.provision(volume).await?;
        Err(FlameError::InvalidState(
            "created volume failed capability validation".into(),
        ))
    }
    async fn recover(&self, volume: &Volume) -> Result<ProvisionedVolume, FlameError> {
        self.0.provision(volume).await
    }
    async fn delete(&self, volume: &Volume) -> Result<(), FlameError> {
        self.0.delete(volume).await
    }
}

#[tokio::test]
async fn failed_readiness_does_not_prevent_explicit_backend_cleanup() {
    let directory = tempfile::tempdir().unwrap();
    let mut manager = setup(directory.path(), Arc::new(Backend::default())).await;
    let driver = Arc::new(RejectedBackend(Backend::default()));
    manager.drivers.insert("nfs".into(), driver.clone());
    manager.create(attrs("data")).await.unwrap();
    manager.reconcile_once().await.unwrap();
    assert_eq!(driver.0.handles.lock().unwrap().len(), 1);
    assert!(manager.get("data").await.unwrap().volume_handle.is_none());
    manager.delete("data").await.unwrap();
    manager.reconcile_once().await.unwrap();
    assert!(driver.0.handles.lock().unwrap().is_empty());
    assert_eq!(driver.0.deletes.load(Ordering::SeqCst), 1);
    assert!(matches!(
        manager.get("data").await,
        Err(FlameError::NotFound(_))
    ));
}

#[tokio::test]
async fn deleting_unstarted_intent_does_not_contact_csi() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Arc::new(Backend::default());
    let manager = setup(directory.path(), backend.clone()).await;
    manager.create(attrs("data")).await.unwrap();
    manager.delete("data").await.unwrap();
    manager.reconcile_once().await.unwrap();
    assert!(matches!(
        manager.get("data").await,
        Err(FlameError::NotFound(_))
    ));
    assert_eq!(backend.creates.load(Ordering::SeqCst), 0);
    assert_eq!(backend.deletes.load(Ordering::SeqCst), 0);
}
