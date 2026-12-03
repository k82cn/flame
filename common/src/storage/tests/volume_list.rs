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
    let directory = tempfile::tempdir().unwrap();
    let mut context = FlameClusterContext::default();
    context.cluster.storage = format!("fs://{}", directory.path().display());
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
