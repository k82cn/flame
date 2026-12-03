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
use common::apis::{Volume, VolumeAttributes};

fn attributes(name: &str) -> VolumeAttributes {
    VolumeAttributes {
        name: name.into(),
        driver: "nfs".into(),
        parameters: Default::default(),
        capacity_bytes: None,
        read_only: false,
    }
}

#[tokio::test]
async fn none_storage_frontend_accepts_and_reads_volume_intent_without_csi() {
    let mut context = common::ctx::FlameClusterContext::default();
    context.cluster.storage = "none".into();
    context
        .cluster
        .volumes
        .insert("nfs".into(), "unix:///unused/controller.sock".into());
    let controller = crate::controller::new_ptr(crate::storage::new_ptr(&context).await.unwrap());
    let flame = Flame {
        volumes: std::sync::Arc::new(crate::volumes::VolumeManager::new(controller.clone())),
        controller,
        cluster_default_resreq: None,
    };
    let created = Frontend::create_volume(
        &flame,
        Request::new(rpc::CreateVolumeRequest {
            attributes: Some((&attributes("DATA")).into()),
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(created.state, rpc::VolumeState::Provisioning as i32);
    assert!(created.volume_handle.is_none());
    let read = Frontend::get_volume(
        &flame,
        Request::new(rpc::GetVolumeRequest {
            name: "data".into(),
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(read.id, created.id);
    let listed = Frontend::list_volumes(&flame, Request::new(rpc::ListVolumesRequest::default()))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.volumes.len(), 1);
    Frontend::delete_volume(
        &flame,
        Request::new(rpc::DeleteVolumeRequest {
            name: "data".into(),
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        flame
            .controller
            .get_volume("data")
            .await
            .unwrap()
            .unwrap()
            .state,
        apis::VolumeState::Deleting
    );
}

async fn service() -> (Flame, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let mut context = common::ctx::FlameClusterContext::default();
    context.cluster.storage = format!("fs://{}", directory.path().display());
    context
        .cluster
        .volumes
        .insert("nfs".into(), "unix:///unused/controller.sock".into());
    let storage = crate::storage::new_ptr(&context).await.unwrap();
    let controller = crate::controller::new_ptr(storage);
    (
        Flame {
            volumes: std::sync::Arc::new(crate::volumes::VolumeManager::new(controller.clone())),
            controller,
            cluster_default_resreq: None,
        },
        directory,
    )
}

#[tokio::test]
async fn volume_handlers_use_existing_frontend_validation_and_status_mapping() {
    let (flame, _directory) = service().await;
    assert_eq!(
        Frontend::create_volume(
            &flame,
            Request::new(rpc::CreateVolumeRequest { attributes: None })
        )
        .await
        .unwrap_err()
        .code(),
        tonic::Code::InvalidArgument
    );
    assert_eq!(
        Frontend::get_volume(
            &flame,
            Request::new(rpc::GetVolumeRequest {
                name: "../invalid".into()
            })
        )
        .await
        .unwrap_err()
        .code(),
        tonic::Code::InvalidArgument
    );
    assert_eq!(
        Frontend::get_volume(
            &flame,
            Request::new(rpc::GetVolumeRequest {
                name: "missing".into()
            })
        )
        .await
        .unwrap_err()
        .code(),
        tonic::Code::NotFound
    );
    assert_eq!(
        Frontend::delete_volume(
            &flame,
            Request::new(rpc::DeleteVolumeRequest {
                name: "missing".into()
            })
        )
        .await
        .unwrap()
        .into_inner()
        .return_code,
        0
    );
    let mut volume = Volume::new(attributes("data"));
    volume.state = apis::VolumeState::Ready;
    volume.driver_name = Some("nfs.csi.k8s.io".into());
    volume.volume_handle = Some("opaque-handle".into());
    let volume = flame
        .controller
        .storage()
        .create_volume(&volume)
        .await
        .unwrap();
    flame
        .controller
        .storage()
        .create_session(apis::SessionAttributes {
            id: uuid::Uuid::new_v4().to_string(),
            application: "app".into(),
            volumes: std::collections::HashMap::from([(
                "data".into(),
                apis::VolumeMount {
                    mount_path: "/data".into(),
                    read_only: false,
                },
            )]),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        Frontend::delete_volume(
            &flame,
            Request::new(rpc::DeleteVolumeRequest {
                name: "data".into()
            })
        )
        .await
        .unwrap_err()
        .code(),
        tonic::Code::InvalidArgument
    );
    let found = Frontend::get_volume(
        &flame,
        Request::new(rpc::GetVolumeRequest {
            name: "DATA".into(),
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(found.id, volume.id);
    assert_eq!(found.state, rpc::VolumeState::Ready as i32);
}

#[tokio::test]
async fn volume_list_uses_filtered_storage_pages_and_shared_validation() {
    let (flame, _directory) = service().await;
    for name in ["gamma", "alpha", "beta"] {
        flame
            .controller
            .storage()
            .create_volume(&Volume::new(attributes(name)))
            .await
            .unwrap();
    }
    let response = Frontend::list_volumes(
        &flame,
        Request::new(rpc::ListVolumesRequest {
            names: vec!["GAMMA".into(), "ALPHA".into(), "alpha".into()],
            paging: Some(rpc::Paging {
                limit: 1,
                number: 2,
                total: Some(999),
            }),
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert_eq!(response.volumes.len(), 1);
    assert_eq!(
        response.volumes[0].attributes.as_ref().unwrap().name,
        "gamma"
    );
    assert_eq!(response.paging.unwrap().total, Some(2));
    let missing = Frontend::list_volumes(
        &flame,
        Request::new(rpc::ListVolumesRequest {
            names: vec!["missing".into()],
            paging: None,
        }),
    )
    .await
    .unwrap()
    .into_inner();
    assert!(missing.volumes.is_empty());
    for request in [
        rpc::ListVolumesRequest {
            names: vec!["../invalid".into()],
            paging: None,
        },
        rpc::ListVolumesRequest {
            names: vec![],
            paging: Some(rpc::Paging {
                limit: 1001,
                number: 1,
                total: None,
            }),
        },
    ] {
        assert_eq!(
            Frontend::list_volumes(&flame, Request::new(request))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
    }
}
