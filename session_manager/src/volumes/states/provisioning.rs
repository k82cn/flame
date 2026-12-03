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
use common::apis::Volume;
use common::FlameError;

use crate::controller::ControllerPtr;

use super::super::csi::Controller as Engine;
use super::{provision, State};

pub struct ProvisioningState {
    pub(super) controller: ControllerPtr,
    pub(super) engine: Arc<dyn Engine>,
    pub(super) volume: Volume,
}

#[async_trait]
impl State for ProvisioningState {
    async fn execute(&mut self) -> Result<Volume, FlameError> {
        provision(&self.controller, &self.engine, self.volume.clone()).await
    }
}
