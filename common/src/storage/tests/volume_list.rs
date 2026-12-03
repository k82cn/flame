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
use crate::apis::{Volume, VolumeAttributes, VolumeFilter};
use rpc::flame::v1 as rpc;

#[tokio::test]
async fn volume_lists_use_canonical_filters_ordered_pages_and_filtered_total() {
    for in_memory in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut context = FlameClusterContext::default();
        context.cluster.storage = if in_memory {
            "none".into()
        } else {
            format!("fs://{}", directory.path().display())
        };
        let storage = new_ptr(&context).await.unwrap();
        for name in ["gamma", "alpha", "beta"] {
            storage
                .create_volume(&Volume::new(VolumeAttributes {
                    name: name.into(),
                    driver: "nfs".into(),
                    parameters: HashMap::new(),
                    capacity_bytes: None,
                    read_only: false,
                }))
                .await
                .unwrap();
        }
        let filter = VolumeFilter::try_from(rpc::ListVolumesRequest {
            names: vec!["GAMMA".into(), "ALPHA".into(), "alpha".into()],
            paging: Some(rpc::Paging {
                limit: 1,
                number: 2,
                total: Some(999),
            }),
        })
        .unwrap();
        let page = storage.list_volumes(Some(&filter)).await.unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].name(), "gamma");
        assert_eq!(page.paging.total(), Some(2));

        let all = storage.list_volumes(None).await.unwrap();
        assert_eq!(
            all.iter().map(Volume::name).collect::<Vec<_>>(),
            vec!["alpha", "beta", "gamma"]
        );
        assert_eq!(all.paging.total(), Some(3));
        for names in [vec![], vec!["missing".into()]] {
            let page = storage
                .list_volumes(Some(&VolumeFilter {
                    names: Some(names),
                    paging: None,
                }))
                .await
                .unwrap();
            assert!(page.is_empty());
            assert_eq!(page.paging.total(), Some(0));
        }

        // Internal callers use the same case-insensitive name contract as RPC callers.
        let page = storage
            .list_volumes(Some(&VolumeFilter {
                names: Some(vec!["BETA".into()]),
                paging: None,
            }))
            .await
            .unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].name(), "beta");
        assert!(storage
            .list_volumes(Some(&VolumeFilter {
                names: Some(vec!["../invalid".into()]),
                paging: None,
            }))
            .await
            .is_err());
    }
}

#[tokio::test]
async fn none_volumes_share_cache_events_and_live_reference_checks() {
    use crate::apis::{VolumeMount, VolumeState};

    let mut context = FlameClusterContext::default();
    context.cluster.storage = "none".into();
    let storage = new_ptr(&context).await.unwrap();
    let request = Volume::new(VolumeAttributes {
        name: "workspace".into(),
        driver: "nfs".into(),
        parameters: HashMap::new(),
        capacity_bytes: None,
        read_only: false,
    });
    let (left, right) = tokio::join!(
        storage.create_volume(&request),
        storage.create_volume(&request)
    );
    let original = left.unwrap();
    assert_eq!(right.unwrap(), original);
    let shared = storage.get_volume_ptr("WORKSPACE").await.unwrap();
    let mut ready = original.clone();
    ready.state = VolumeState::Ready;
    ready.driver_name = Some("nfs.csi.k8s.io".into());
    ready.volume_handle = Some("opaque".into());
    let ready = storage.update_volume(&ready).await.unwrap();
    assert!(Arc::ptr_eq(
        &shared,
        &storage.get_volume_ptr("workspace").await.unwrap()
    ));
    assert_eq!(lock_ptr!(shared).unwrap().revision, ready.revision);
    let recorded = Event {
        code: 1,
        message: Some("volume event".into()),
        creation_time: chrono::DateTime::from_timestamp_millis(Utc::now().timestamp_millis())
            .unwrap(),
    };
    let scope = EventScope::from(&ready);
    storage
        .record_event(scope.clone(), recorded.clone())
        .await
        .unwrap();
    let page = storage.list_volumes(None).await.unwrap();
    assert_eq!(page[0].events, vec![recorded.clone()]);
    assert!(storage.engine.find_volumes().await.unwrap()[0]
        .events
        .is_empty());
    let session = storage
        .create_session(SessionAttributes {
            id: "volume-user".into(),
            application: "test-app".into(),
            volumes: [(
                "workspace".into(),
                VolumeMount {
                    mount_path: "/workspace".into(),
                    read_only: false,
                },
            )]
            .into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(matches!(
        storage
            .update_volume_state(&ready, VolumeState::Deleting)
            .await,
        Err(FlameError::InvalidState(_))
    ));
    storage.close_session(session.id).await.unwrap();
    // Retained executor mount cleanup still blocks deletion after session close.
    {
        let mut executors = lock_ptr!(storage.executors).unwrap();
        executors.insert(
            "volume-executor".into(),
            stdng::new_ptr(Executor {
                id: "volume-executor".into(),
                volumes: [(
                    "workspace".into(),
                    VolumeMount {
                        mount_path: "/workspace".into(),
                        read_only: false,
                    },
                )]
                .into(),
                ..Default::default()
            }),
        );
    }
    assert!(matches!(
        storage
            .update_volume_state(&ready, VolumeState::Deleting)
            .await,
        Err(FlameError::InvalidState(_))
    ));
    {
        let mut executors = lock_ptr!(storage.executors).unwrap();
        executors.remove("volume-executor");
    }
    let deleting = storage
        .update_volume_state(&ready, VolumeState::Deleting)
        .await
        .unwrap();
    assert_eq!(deleting.events, vec![recorded]);
    storage
        .delete_volume(deleting.name(), &deleting.id, deleting.revision)
        .await
        .unwrap();
    storage
        .delete_volume(deleting.name(), &deleting.id, deleting.revision)
        .await
        .unwrap();
    assert!(storage.event_manager.find_events(scope).unwrap().is_empty());
    assert!(storage.list_volumes(None).await.unwrap().is_empty());
    let replacement = storage
        .create_volume(&Volume::new(request.attributes))
        .await
        .unwrap();
    assert_ne!(replacement.id, original.id);
    assert!(replacement.events.is_empty());
    assert!(!Arc::ptr_eq(
        &shared,
        &storage.get_volume_ptr("workspace").await.unwrap()
    ));
    assert!(matches!(
        storage
            .delete_volume(original.name(), &original.id, replacement.revision)
            .await,
        Err(FlameError::VersionMismatch(_))
    ));
    assert_eq!(
        storage.get_volume("workspace").await.unwrap(),
        Some(replacement)
    );
    let new_storage = new_ptr(&context).await.unwrap();
    assert!(new_storage.list_volumes(None).await.unwrap().is_empty());
}

#[test]
fn volume_filter_converts_wire_defaults_and_rejects_invalid_names_or_paging() {
    let all = VolumeFilter::try_from(rpc::ListVolumesRequest::default()).unwrap();
    assert!(all.names.is_none());
    assert!(all.paging.is_some());
    let canonical = VolumeFilter::try_from(rpc::ListVolumesRequest {
        names: vec!["Data".into()],
        ..Default::default()
    })
    .unwrap();
    assert_eq!(canonical.names, Some(vec!["data".into()]));
    assert!(VolumeFilter::try_from(rpc::ListVolumesRequest {
        names: vec!["../invalid".into()],
        ..Default::default()
    })
    .is_err());
    assert!(VolumeFilter::try_from(rpc::ListVolumesRequest {
        paging: Some(rpc::Paging {
            limit: 1001,
            number: 1,
            total: None
        }),
        ..Default::default()
    })
    .is_err());
}
