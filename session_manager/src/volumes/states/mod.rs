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

use std::sync::Arc;

use async_trait::async_trait;
use common::apis::{Event, EventScope, Volume, VolumeState};
use common::FlameError;

use crate::controller::ControllerPtr;

use super::csi::Controller as Engine;

mod deleting;
mod failed;
mod provisioning;
mod ready;

pub use deleting::DeletingState;
pub use failed::FailedState;
pub use provisioning::ProvisioningState;
pub use ready::ReadyState;

#[async_trait]
pub trait State: Send {
    async fn execute(&mut self) -> Result<Volume, FlameError>;
}

pub fn from(controller: ControllerPtr, engine: Arc<dyn Engine>, volume: Volume) -> Box<dyn State> {
    match volume.state {
        VolumeState::Provisioning => Box::new(ProvisioningState {
            controller,
            engine,
            volume,
        }),
        VolumeState::Ready => Box::new(ReadyState { volume }),
        VolumeState::Deleting => Box::new(DeletingState {
            controller,
            engine,
            volume,
        }),
        VolumeState::Failed => Box::new(FailedState {
            controller,
            engine,
            volume,
        }),
    }
}

async fn current(controller: &ControllerPtr, observed: &Volume) -> Result<Volume, FlameError> {
    let current = controller
        .get_volume(observed.name())
        .await?
        .ok_or_else(|| FlameError::NotFound(format!("volume <{}> not found", observed.name())))?;
    if current.id != observed.id {
        return Err(FlameError::VersionMismatch(format!(
            "volume <{}> was replaced",
            observed.name()
        )));
    }
    Ok(current)
}

/// Save canonical driver identity before any backend allocation. Metadata
/// guards remain in Storage and never span a CSI request.
async fn identify(
    controller: &ControllerPtr,
    engine: &Arc<dyn Engine>,
    volume: Volume,
) -> Result<Volume, FlameError> {
    if volume.driver_name.is_some() {
        return Ok(volume);
    }
    let name = engine.identity().await?;
    let mut current = current(controller, &volume).await?;
    current.driver_name = Some(name);
    controller.update_volume(&current).await
}

async fn failure(
    controller: &ControllerPtr,
    volume: &Volume,
    code: i32,
    operation: &str,
    error: &FlameError,
) {
    let _ = controller
        .record_event(
            EventScope::from(volume),
            Event {
                code,
                message: Some(format!("Volume {operation} failed: {error}")),
                creation_time: chrono::Utc::now(),
            },
        )
        .await;
}

pub(super) async fn provision(
    controller: &ControllerPtr,
    engine: &Arc<dyn Engine>,
    observed: Volume,
) -> Result<Volume, FlameError> {
    let result = async {
        let volume = identify(controller, engine, observed.clone()).await?;
        let provisioned = engine.provision(&volume).await?;
        let mut current = current(controller, &volume).await?;
        if current.driver_name.as_deref() != Some(&provisioned.driver_name)
            || provisioned.volume_handle.is_empty()
            || provisioned.capacity_bytes == Some(0)
        {
            return Err(FlameError::InvalidState(
                "CSI returned inconsistent volume identity or capacity".into(),
            ));
        }
        current.volume_handle = Some(provisioned.volume_handle);
        current.volume_context = provisioned.volume_context;
        current.capacity_bytes = provisioned.capacity_bytes;
        // Delete requests may arrive while CreateVolume is in flight.
        // Preserve that intent while retaining the handle needed for cleanup.
        if current.state != VolumeState::Deleting {
            current.state = VolumeState::Ready;
        }
        controller.update_volume(&current).await
    }
    .await;
    if let Err(error) = &result {
        failure(controller, &observed, 2001, "provision", error).await;
    }
    result
}

pub(super) async fn remove(
    controller: &ControllerPtr,
    engine: &Arc<dyn Engine>,
    observed: Volume,
) -> Result<Volume, FlameError> {
    let result = async {
        let stored = current(controller, &observed).await?;
        if stored.state != VolumeState::Deleting {
            return Ok(stored);
        }
        // Reconfirm the durable deletion commit before every backend attempt,
        // including retry after an uncertain metadata write.
        let volume = controller
            .update_volume_state(&stored, VolumeState::Deleting)
            .await?;
        // Identity is persisted before every CreateVolume side effect.
        // Without it, this request has never allocated backend storage.
        if volume.driver_name.is_none() && volume.volume_handle.is_none() {
            controller
                .delete_volume(volume.name(), volume.id(), volume.revision)
                .await?;
            return Ok(volume);
        }
        let volume = if volume.volume_handle.is_none() {
            let volume = identify(controller, engine, volume).await?;
            let provisioned = engine.recover(&volume).await?;
            let mut recovered = current(controller, &volume).await?;
            if recovered.driver_name.as_deref() != Some(&provisioned.driver_name)
                || provisioned.volume_handle.is_empty()
            {
                return Err(FlameError::InvalidState(
                    "CSI returned inconsistent recovery identity".into(),
                ));
            }
            recovered.volume_handle = Some(provisioned.volume_handle);
            recovered.volume_context = provisioned.volume_context;
            recovered.capacity_bytes = provisioned.capacity_bytes;
            controller.update_volume(&recovered).await?
        } else {
            volume
        };
        engine.delete(&volume).await?;
        controller
            .delete_volume(volume.name(), volume.id(), volume.revision)
            .await?;
        Ok(volume)
    }
    .await;
    if let Err(error) = &result {
        failure(controller, &observed, 2002, "delete", error).await;
    }
    result
}
