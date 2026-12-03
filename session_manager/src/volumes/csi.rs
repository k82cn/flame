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
use std::time::Duration;

use async_trait::async_trait;
use common::apis::Volume;
use common::FlameError;
use rpc::csi::v1 as csi;
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Request, Status};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub struct ProvisionedVolume {
    pub driver_name: String,
    pub volume_handle: String,
    pub volume_context: HashMap<String, String>,
    pub capacity_bytes: Option<u64>,
}

/// CSI Controller engine. Identity is persisted before any provisioning side effect.
#[async_trait]
pub trait Controller: Send + Sync {
    async fn identity(&self) -> Result<String, FlameError>;
    async fn provision(&self, volume: &Volume) -> Result<ProvisionedVolume, FlameError>;
    /// Recover backend identity for deletion without requiring workload readiness.
    async fn recover(&self, volume: &Volume) -> Result<ProvisionedVolume, FlameError> {
        self.provision(volume).await
    }
    async fn delete(&self, volume: &Volume) -> Result<(), FlameError>;
}

#[derive(Clone)]
pub struct CsiController {
    endpoint: url::Url,
    timeout: Duration,
}

impl CsiController {
    pub fn new(endpoint: &str) -> Result<Self, FlameError> {
        let endpoint = url::Url::parse(endpoint)
            .map_err(|error| FlameError::InvalidConfig(format!("invalid CSI endpoint: {error}")))?;
        let valid = endpoint.username().is_empty()
            && endpoint.password().is_none()
            && endpoint.query().is_none()
            && endpoint.fragment().is_none()
            && match endpoint.scheme() {
                "unix" => {
                    endpoint.host_str().is_none()
                        && endpoint.path().starts_with('/')
                        && endpoint.path().len() > 1
                        && !endpoint.path().contains('%')
                }
                "tcp" => {
                    endpoint.host_str().is_some()
                        && endpoint.port().is_some_and(|port| port != 0)
                        && matches!(endpoint.path(), "" | "/")
                }
                _ => false,
            };
        if !valid {
            return Err(FlameError::InvalidConfig(
                "CSI endpoint must be unix:///absolute/socket or tcp://host:port without credentials/query".into(),
            ));
        }
        Ok(Self {
            endpoint,
            timeout: DEFAULT_TIMEOUT,
        })
    }

    async fn connect(&self) -> Result<Channel, FlameError> {
        let connect = async {
            if self.endpoint.scheme() == "unix" {
                #[cfg(unix)]
                {
                    use hyper_util::rt::TokioIo;
                    use tokio::net::UnixStream;
                    use tower::service_fn;
                    let path = self.endpoint.path().to_string();
                    return Endpoint::from_static("http://[::]:50051")
                        .connect_timeout(self.timeout)
                        .timeout(self.timeout)
                        .connect_with_connector(service_fn(move |_| {
                            let path = path.clone();
                            async move { UnixStream::connect(path).await.map(TokioIo::new) }
                        }))
                        .await
                        .map_err(network_error);
                }
                #[cfg(not(unix))]
                return Err(FlameError::InvalidConfig(
                    "CSI Unix sockets require Unix".into(),
                ));
            }
            let uri = self.endpoint.as_str().replacen("tcp://", "http://", 1);
            Endpoint::from_shared(uri)
                .map_err(network_error)?
                .connect_timeout(self.timeout)
                .timeout(self.timeout)
                .connect()
                .await
                .map_err(network_error)
        };
        tokio::time::timeout(self.timeout, connect)
            .await
            .map_err(|_| FlameError::Network("CSI connection deadline exceeded".into()))?
    }

    fn request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        request.set_timeout(self.timeout);
        request
    }

    async fn negotiate(&self) -> Result<(Channel, String), FlameError> {
        let channel = self.connect().await?;
        let mut identity = csi::identity_client::IdentityClient::new(channel.clone());
        let info = identity
            .get_plugin_info(self.request(csi::GetPluginInfoRequest {}))
            .await
            .map_err(csi_error)?
            .into_inner();
        let name = &info.name;
        if name.is_empty()
            || name.len() > 63
            || !name.as_bytes()[0].is_ascii_alphanumeric()
            || !name.as_bytes()[name.len() - 1].is_ascii_alphanumeric()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
            || info.vendor_version.is_empty()
        {
            return Err(FlameError::InvalidState(
                "CSI plugin returned invalid identity".into(),
            ));
        }
        let caps = identity
            .get_plugin_capabilities(self.request(csi::GetPluginCapabilitiesRequest {}))
            .await
            .map_err(csi_error)?
            .into_inner();
        let mut controller_service = false;
        for cap in caps.capabilities {
            if let Some(csi::plugin_capability::Type::Service(service)) = cap.r#type {
                use csi::plugin_capability::service::Type;
                if service.r#type == Type::VolumeAccessibilityConstraints as i32 {
                    return Err(FlameError::InvalidConfig(
                        "CSI topology constraints are not supported".into(),
                    ));
                }
                controller_service |= service.r#type == Type::ControllerService as i32;
            }
        }
        if !controller_service {
            return Err(FlameError::InvalidConfig(
                "CSI plugin does not advertise a Controller service".into(),
            ));
        }
        let probe = identity
            .probe(self.request(csi::ProbeRequest {}))
            .await
            .map_err(csi_error)?
            .into_inner();
        if probe.ready == Some(false) {
            return Err(FlameError::Network("CSI plugin is not ready".into()));
        }
        let mut controller = csi::controller_client::ControllerClient::new(channel.clone());
        let caps = controller
            .controller_get_capabilities(self.request(csi::ControllerGetCapabilitiesRequest {}))
            .await
            .map_err(csi_error)?
            .into_inner();
        let mut create_delete = false;
        for cap in caps.capabilities {
            if let Some(csi::controller_service_capability::Type::Rpc(rpc)) = cap.r#type {
                use csi::controller_service_capability::rpc::Type;
                if rpc.r#type == Type::PublishUnpublishVolume as i32 {
                    return Err(FlameError::InvalidConfig(
                        "CSI Controller attachment is not supported".into(),
                    ));
                }
                create_delete |= rpc.r#type == Type::CreateDeleteVolume as i32;
            }
        }
        if !create_delete {
            return Err(FlameError::InvalidConfig(
                "CSI Controller must support CreateVolume/DeleteVolume".into(),
            ));
        }
        Ok((channel, info.name))
    }

    async fn checked_controller(
        &self,
        volume: &Volume,
    ) -> Result<(csi::controller_client::ControllerClient<Channel>, String), FlameError> {
        let (channel, name) = self.negotiate().await?;
        if volume.driver_name.as_deref() != Some(name.as_str()) {
            return Err(FlameError::InvalidState(
                "CSI driver identity differs from persisted volume identity".into(),
            ));
        }
        Ok((csi::controller_client::ControllerClient::new(channel), name))
    }
    /// Replay only the original Create request. The returned handle may be used
    /// to clean up storage even when subsequent readiness validation fails.
    async fn create(
        &self,
        volume: &Volume,
    ) -> Result<
        (
            csi::controller_client::ControllerClient<Channel>,
            String,
            csi::Volume,
        ),
        FlameError,
    > {
        volume.validate()?;
        let capacity_range = volume
            .attributes
            .capacity_bytes
            .map(|capacity| {
                i64::try_from(capacity)
                    .map(|required_bytes| csi::CapacityRange {
                        required_bytes,
                        limit_bytes: 0,
                    })
                    .map_err(|_| {
                        FlameError::InvalidConfig("CSI capacity exceeds signed 64-bit range".into())
                    })
            })
            .transpose()?;
        let (mut client, driver_name) = self.checked_controller(volume).await?;
        let response = client
            .create_volume(self.request(csi::CreateVolumeRequest {
                name: volume.id().to_string(),
                capacity_range,
                volume_capabilities: vec![volume_capability(volume)],
                parameters: volume.attributes.parameters.clone(),
                ..Default::default()
            }))
            .await
            .map_err(csi_error)?
            .into_inner();
        let created = response.volume.ok_or_else(|| {
            FlameError::InvalidState("CSI CreateVolume returned no volume".into())
        })?;
        if created.volume_id.is_empty() {
            return Err(FlameError::InvalidState(
                "CSI CreateVolume returned an empty handle".into(),
            ));
        }
        Ok((client, driver_name, created))
    }
}

fn volume_capability(volume: &Volume) -> csi::VolumeCapability {
    csi::VolumeCapability {
        access_type: Some(csi::volume_capability::AccessType::Mount(
            csi::volume_capability::MountVolume::default(),
        )),
        access_mode: Some(csi::volume_capability::AccessMode {
            mode: if volume.attributes.read_only {
                csi::volume_capability::access_mode::Mode::MultiNodeReaderOnly as i32
            } else {
                csi::volume_capability::access_mode::Mode::MultiNodeMultiWriter as i32
            },
        }),
    }
}

#[async_trait]
impl Controller for CsiController {
    async fn identity(&self) -> Result<String, FlameError> {
        self.negotiate().await.map(|(_, name)| name)
    }

    async fn provision(&self, volume: &Volume) -> Result<ProvisionedVolume, FlameError> {
        let (mut client, driver_name, created) = self.create(volume).await?;
        if created.capacity_bytes < 0
            || (created.capacity_bytes > 0
                && volume
                    .attributes
                    .capacity_bytes
                    .is_some_and(|capacity| (created.capacity_bytes as u64) < capacity))
            || !created.accessible_topology.is_empty()
            || created.content_source.is_some()
        {
            return Err(FlameError::InvalidState("CSI CreateVolume returned invalid handle, capacity or unsupported topology/content source".into()));
        }
        let validated = client
            .validate_volume_capabilities(self.request(csi::ValidateVolumeCapabilitiesRequest {
                volume_id: created.volume_id.clone(),
                volume_context: created.volume_context.clone(),
                volume_capabilities: vec![volume_capability(volume)],
                parameters: volume.attributes.parameters.clone(),
                ..Default::default()
            }))
            .await
            .map_err(csi_error)?
            .into_inner();
        let confirmed = validated.confirmed.ok_or_else(|| {
            FlameError::InvalidState("CSI Controller rejected requested volume capabilities".into())
        })?;
        if !confirmed
            .volume_capabilities
            .contains(&volume_capability(volume))
        {
            return Err(FlameError::InvalidState(
                "CSI Controller did not confirm requested filesystem access mode".into(),
            ));
        }
        Ok(ProvisionedVolume {
            driver_name,
            volume_handle: created.volume_id,
            volume_context: created.volume_context,
            capacity_bytes: (created.capacity_bytes > 0).then_some(created.capacity_bytes as u64),
        })
    }

    async fn recover(&self, volume: &Volume) -> Result<ProvisionedVolume, FlameError> {
        let (_, driver_name, created) = self.create(volume).await?;
        // This descriptor is retained only in DELETING state. A backend handle
        // must remain deletable even when capacity/topology/capabilities are not
        // acceptable for workload use. Negative/unknown capacity is not stored.
        Ok(ProvisionedVolume {
            driver_name,
            volume_handle: created.volume_id,
            volume_context: created.volume_context,
            capacity_bytes: (created.capacity_bytes > 0).then_some(created.capacity_bytes as u64),
        })
    }

    async fn delete(&self, volume: &Volume) -> Result<(), FlameError> {
        let handle = volume
            .volume_handle
            .as_deref()
            .filter(|handle| !handle.is_empty())
            .ok_or_else(|| {
                FlameError::InvalidState(
                    "CSI DeleteVolume requires a recovered volume handle".into(),
                )
            })?;
        let (mut client, _) = self.checked_controller(volume).await?;
        client
            .delete_volume(self.request(csi::DeleteVolumeRequest {
                volume_id: handle.to_string(),
                ..Default::default()
            }))
            .await
            .map_err(csi_error)?;
        Ok(())
    }
}

fn network_error(error: impl std::fmt::Display) -> FlameError {
    FlameError::Network(format!("CSI transport: {error}"))
}

fn csi_error(error: Status) -> FlameError {
    // CSI diagnostics may contain backend credentials/paths; preserve the code,
    // while the lifecycle manager records a safe event for the resource.
    let message = format!("CSI Controller returned {}", error.code());
    match error.code() {
        Code::InvalidArgument | Code::OutOfRange | Code::Unimplemented => {
            FlameError::InvalidConfig(message)
        }
        Code::AlreadyExists => FlameError::AlreadyExist(message),
        Code::FailedPrecondition => FlameError::InvalidState(message),
        _ => FlameError::Network(message),
    }
}

#[cfg(test)]
mod tests;
