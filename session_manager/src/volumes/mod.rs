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

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::controller::ControllerPtr;
use common::apis::{normalize_volume_name, Volume, VolumeAttributes, VolumeState};
use common::FlameError;
use futures::{stream, StreamExt};

pub mod csi;
mod states;

use csi::{Controller, CsiController};

/// The single lifecycle worker performs CSI calls for persisted volume intent.
/// Frontend requests only create records or request state transitions.
pub(crate) struct VolumeManager {
    controller: ControllerPtr,
    #[cfg(test)]
    drivers: HashMap<String, Arc<dyn Controller>>,
}

impl VolumeManager {
    pub(crate) fn new(controller: ControllerPtr) -> Self {
        Self {
            controller,
            #[cfg(test)]
            drivers: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn storage(&self) -> &common::storage::StoragePtr {
        self.controller.storage()
    }

    fn driver(&self, volume: &Volume) -> Result<Arc<dyn Controller>, FlameError> {
        #[cfg(test)]
        if let Some(driver) = self.drivers.get(&volume.attributes.driver) {
            return Ok(driver.clone());
        }
        let endpoint = self
            .controller
            .storage()
            .context()
            .cluster
            .volumes
            .get(&volume.attributes.driver)
            .ok_or_else(|| {
                FlameError::InvalidConfig(format!(
                    "volume driver <{}> is not configured in cluster.volumes",
                    volume.attributes.driver
                ))
            })?;
        Ok(Arc::new(CsiController::new(endpoint)?))
    }

    fn require_durable(&self) -> Result<(), FlameError> {
        if self.controller.storage().context().cluster.storage == "none" {
            return Err(FlameError::InvalidConfig(
                "volume lifecycle requires durable storage".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn create(
        &self,
        mut attributes: VolumeAttributes,
    ) -> Result<Volume, FlameError> {
        self.require_durable()?;
        attributes.name = normalize_volume_name(&attributes.name)?;
        if attributes
            .capacity_bytes
            .is_some_and(|capacity| capacity > i64::MAX as u64)
        {
            return Err(FlameError::InvalidConfig(
                "volume capacity exceeds CSI signed byte range".into(),
            ));
        }
        let proposed = Volume::new(attributes);
        proposed.validate()?;
        // Reject malformed/unconfigured requests without reserving a public name.
        self.driver(&proposed)?;
        self.controller.create_volume(&proposed).await
    }

    pub(crate) async fn get(&self, name: &str) -> Result<Volume, FlameError> {
        self.require_durable()?;
        let name = normalize_volume_name(name)?;
        self.controller
            .get_volume(&name)
            .await?
            .ok_or_else(|| FlameError::NotFound(format!("volume <{name}> not found")))
    }

    pub(crate) async fn list(
        &self,
        filter: Option<&common::apis::VolumeFilter>,
    ) -> Result<common::apis::Page<Volume>, FlameError> {
        self.require_durable()?;
        self.controller.list_volumes(filter).await
    }

    /// Acknowledge durable deletion intent; only the manager worker calls CSI.
    pub(crate) async fn delete(&self, name: &str) -> Result<(), FlameError> {
        self.require_durable()?;
        let name = normalize_volume_name(name)?;
        if let Some(volume) = self.controller.get_volume(&name).await? {
            self.controller
                .update_volume_state(&volume, VolumeState::Deleting)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn reconcile_once(&self) -> Result<(), FlameError> {
        if self.controller.storage().context().cluster.storage == "none" {
            return Ok(());
        }
        let volumes = self.controller.find_volumes().await?;
        let operations = stream::iter(
            volumes
                .into_iter()
                .filter(|volume| volume.state != VolumeState::Ready)
                .map(|observed| async move {
                    let Some(current) = self.controller.get_volume(observed.name()).await? else {
                        return Ok(());
                    };
                    // A same-name replacement is a different operation.
                    if current.id != observed.id {
                        return Ok(());
                    }
                    let engine = self.driver(&current)?;
                    let mut state = states::from(self.controller.clone(), engine, current);
                    state.execute().await.map(|_| ())
                }),
        );
        operations
            .buffer_unordered(16)
            .for_each(|result: Result<(), FlameError>| async move {
                if let Err(error) = result {
                    tracing::warn!(%error, "volume reconciliation deferred");
                }
            })
            .await;
        Ok(())
    }

    pub(crate) async fn run(&self) -> Result<(), FlameError> {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Err(error) = self.reconcile_once().await {
                tracing::warn!(%error, "volume reconciliation deferred");
            }
        }
    }
}

#[cfg(test)]
mod tests;
