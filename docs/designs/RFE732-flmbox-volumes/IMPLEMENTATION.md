# RFE732 implementation and verification

Issue: [#732](https://github.com/xflops/flame/issues/732).
Specification: [FS.md](FS.md).

Implementation is organized into five phases. Phase 1 foundations are
implemented. Phase 2 adds lifecycle operations and mandatory real-NFS CSI
E2E coverage; runtime mounts and transfers remain pending. Session Manager owns
volume lifecycle
and uses its session/executor state rather than a separate consumer registry.
The object-cache process hosts VolumeService. FEM mounts/unmounts during session
bind/unbind while
retaining service instances. NFS is first; hostPath/node-local storage is out of
scope. The earlier flmbox-only prototype is superseded.

## Phase 1: Foundation

**Status:** Implemented. Covers shared types, protocols, persistence and
configuration without enabling CSI operations or volume-backed execution.

- Define VolumeAttributes, Volume, VolumeMount and name-keyed session maps.
  Keep backend handle/context and returned capacity directly on Volume,
  alongside its internal identity/revision, lifecycle state and event read view.
  Use the generic event API merged in
  [PR #735](https://github.com/xflops/flame/pull/735): add Volume scope conversions,
  initialize scopes on creation/recovery, hydrate reads and remove scopes after
  successful metadata deletion. Events are excluded from volume metadata and
  updates cannot replace event history. Preserve session/task event behavior.
  Use Volume.id() directly as the CSI create name; compare immutable normalized
  attributes for retry compatibility without a separate fingerprint field.
  Reuse VolumeMount for both session and executor maps,
  with the existing executor lifecycle indicating bind/unbind progress. Keep
  mounts recorded until confirmed cleanup. Persist recovery information through
  session unbinding and serialization; legacy records default to no volumes.
- Add VolumeService protocol with the shared VolumeFileHeader(name, path, size,
  sha256), PutFile returning Empty and GetFile streaming header/data. Keep
  protocol mirrors and Python/Rust generation paths aligned.
- Add direct endpoint maps at cluster.volumes, cluster.executors.volumes and
  cache.volumes. Preserve cluster.storage/cache.storage and cache.gc.interval;
  no separate timeout or client storage endpoint is introduced.
- Add filesystem volume-record storage with stable identity, name uniqueness,
  versioned updates and restart roundtrips. Canonicalize resource names and
  mount-map keys to ASCII lowercase; reject duplicate case aliases in one map.
  The canonical registry key serializes creation in Flame-owned storage, and
  metadata writes use atomic rename. Use a short-held registry lock and
  per-volume read/write locks, matching sessions/executors; unrelated volumes
  must not serialize behind one volume operation. The `none` backend supports
  the same volume metadata lifecycle in memory without restart persistence.
  Names/aliases are 1–250 ASCII bytes,
  starting alphanumeric and containing only alphanumerics, dot, underscore or
  hyphen; this leaves room for the filesystem metadata suffix. Define
  session/executor mount maps without a separate binding or consumer registry.
- Carry optional empty-default maps through core session/context schemas in
  Python and Rust. Update in-repository public-struct callers and document Rust
  source compatibility. Do not add sandbox convenience APIs or file clients yet.
- Carry mount maps through SDK and server requests without temporary phase-based
  feature-availability guards. All phases ship within the same release.

**Completion checkpoint:** configuration and protocol roundtrips pass, old
session/executor records load with empty mount state, volume records survive
restart and reject identity/version conflicts, separate event history recovers
without being overwritten by metadata updates, workspace/SDK builds succeed,
and existing volume-free behavior stays compatible. Tests land with this phase.

Local verification covers the workspace with all targets/features and Clippy
warnings denied, common/storage and Session Manager unit suites, protocol tests,
Rust core tests with/without macros and Python regressions. CI now verifies
protobuf mirrors and runs Rust core tests without macros as well. No real-NFS
integration or deployed CSI functionality is claimed by this phase.

## Phase 2: Volume lifecycle

**Status:** Implemented; real-NFS acceptance runs in the dedicated CI job.
Runtime session mounts and file transfers are implemented in later phases of
the same release; temporary feature-availability checks are not added.

Frontend CreateVolume/GetVolume/ListVolumes/DeleteVolume use canonical names.
Create persists immutable attributes/UUID and returns Provisioning; matching
retries return the existing operation and differing attributes conflict.
Delete checks use, persists Deleting and acknowledges acceptance. GetVolume
reports readiness/events; NotFound reports completed deletion. RPC acceptance
does not wait for CSI, and read/list remain available while the driver is down.
The supervised VolumeManager worker alone performs CSI, finishing each pass
before the next and handling volumes with bounded parallelism. A delete request
during CreateVolume must preserve Deleting when the worker saves the reply.

Storage follows the session/executor resource-pointer pattern: `VolumePtr` is
`MutexPtr<Volume>`, cached by name and loaded on startup. Guards stay within short
metadata blocks. Session and volume maps use `AsyncPtr`, with actual map guards
covering metadata checks, persistence and cache publication. There is no separate
session_admission lock; operations needing both maps lock sessions before
volumes. Storage getters and snapshot loading are async; scheduler snapshots
and filters stay synchronous. No map guard spans CSI. Storage keeps volume CRUD:
`create_volume` handles idempotent creation, `update_volume` writes metadata, and
`update_volume_state` changes lifecycle state. Failed writes update only their
affected cached resource from persisted metadata. Controller builds its
scheduling cache from Storage, like sessions. Session/executor persistence
does not validate volume readiness. The always-enabled VolumePlugin rejects
missing or non-Ready volumes for allocation and binding using snapshots only.
There is no custom VolumeEntry, cache-state
framework or lifecycle-lock registry. Metadata errors reconcile durable state
using the existing resource update pattern; deletion retries must confirm the
Deleting record before backend cleanup (durable with filesystem storage).
Events remain in EventManager.

The canonical CSI driver identity is persisted before CreateVolume. Unix and
TCP endpoints negotiate Identity/Controller readiness and capabilities with
bounded deadlines. The first profile requires shared filesystem create/delete
without attachment or topology. Strict readiness validation precedes READY;
deletion-only recovery can retrieve a handle even if the created volume failed
readiness checks. DELETING remains recorded until DeleteVolume confirms success.
With filesystem storage, intent and backend identity survive restart. With
`cluster.storage: none`, metadata and events are memory-only and lost when the
Session Manager exits; CSI resources are not automatically deleted on exit.
Operators must clean up orphaned resources externally after a restart. Use
filesystem storage when restart-safe retries or cleanup are required.
CSI lifecycle errors become UUID-scoped events, not metadata error fields.

Volume CRUD relies on the existing FE authentication and transport configuration,
like application/session APIs. It adds no volume-only client-certificate guard,
TLS policy or status mapper. ListVolumes uses VolumeFilter and Storage's shared
Page/pagination path; handlers only convert requests and responses.

Session admission and executor mount publication serialize with the eligibility
check and DELETING commit. Open, suspending and suspended sessions block deletion;
closed sessions alone do not. Any executor mount map, including a pending bind,
cleared session ID, disconnected worker or unresolved cleanup, blocks deletion.
Executor GC preserves such records and restart does not reset pending mounts to
Idle. Map guards are released before CSI I/O. Runtime mount/unmount
cleanup is implemented in Phase 3; request paths carry volume maps without
phase-based rejection.

NFS CSI Lifecycle E2E runs an official pinned driver against a real Linux NFS
export without kubelet. It exercises frontend TLS, CRUD, aliases/conflicts,
actual backend
directories, and lost successful Create/Delete replies followed by Session
Manager restart and reconciliation. The job fails explicitly on missing
NFS/mount capability or failed native-package prerequisites and gates release
publication. See [fixture details](../../../ci/storage/README.md).

- Add Session Manager volume CRUD using FE authentication and stable public request
  identity. Negotiate CSI identity/capabilities, persist intent before side
  effects and reconcile lost Create/Delete responses with original identities.
- Record provisioning/deletion failures through the volume event API initialized
  in Phase 1. Preserve code, message and timestamp history rather than a
  last-error field; internal UUIDs isolate a recreated public name.
- Serialize session references and pending executor binds with volume deletion.
  Extend the existing state model so unknown worker/cleanup state survives GC
  and blocks deletion, without a consumer registry or FEM-to-storage lease RPCs.
- Implement runtime mounting in Phase 3 without temporary release-phase guards.

**Completion checkpoint:** provision/recover/delete through a real or controlled
CSI endpoint; prove duplicate-name/request handling and deletion rejection for
open sessions, pending binds and unresolved executor cleanup.

## Phase 3: Session mounts

**Status:** Pending. Highest architecture risk: runtime mount updates in retained
service instances.

- Complete runtime mount integration for the existing SDK/server request paths.
  No temporary feature-availability or inter-phase negotiation guards are needed;
  all phases ship in the same release.
- Extend the existing snapshot-only VolumePlugin readiness checks with topology,
  identity and runtime capabilities. No network or CSI calls inside filter hooks.
- Add FEM journals and runtime adapters. First prepare the instance/namespace,
  then publish/install mounts before session entry and task admission. Rebind
  reuses the instance only after previous mount cleanup is confirmed.
- Stop tasks, invoke session leave, remove destinations and unpublish last local
  targets before unbind completion. Failed leave/cleanup stays pending, retaining
  mount state and blocking reuse/deletion; do not log-and-continue for volumes.
- Implement Host mount updates and flmbox sandbox exposure; reject unsupported
  CRI/remote/WASM adapters until their session mount mechanisms are implemented.
  Service-instance lifetime remains executor scoped.

**Completion checkpoint:** sessions mount correct destinations/access modes,
unbind removes mounts while retaining instances, rebind changes volume maps
safely, and failures/restarts do not clear mount use before cleanup succeeds.

## Phase 4: File transfers and SDKs

**Status:** Pending.

- Host VolumeService alongside ObjectCacheService, preserving object RPCs,
  storage format and GC. Add volume-level authorization, safe relative-path
  handling and bounded regular-file streaming. Serve through the existing cache
  endpoint; any replica may mount the shared volume on demand with its local
  Node plugin. No persisted transfer endpoint, sticky owner or placement check
  is needed.
- PUT verifies size/SHA-256 before atomic server publication. GET sends the
  shared header first; the SDK verifies all received bytes after successful
  gRPC completion before local publication. Define atomic no-overwrite behavior
  and preserve ambiguous-write errors without blind retries.
- Add lazy cache mounts and local active-operation guards across preparation,
  hashing, streaming, commit and file close. cache.gc.interval collects zero-count
  publications under the same state lock used by acquisition. Journal/retry
  failed cleanup. Each replica manages its own mounts and counters without
  cross-replica coordination. GC unmounts locally and never deletes volume data.
- Add Python and Rust core CRUD/file clients. Rust includes common exports,
  Connection operations and typed session/context maps, without a sandbox/agent
  wrapper. Add Python-only sandbox.volumes[name] handles and map restoration on
  reconnect.
- File RPCs use name-based volume authorization, without session/transfer IDs or
  volume generations. Backend deletion may race transfers under the contract.

**Completion checkpoint:** Python/Rust uploads and downloads interoperate,
checksums and path restrictions are enforced, session-independent transfers
work, and cache GC cannot interrupt ordinary active operations.

## Phase 5: Integration acceptance

**Status:** Pending. Prepare the NFS fixture early; tests accompany every phase.

- Extend .github/workflows/e2e.yaml fast and SDK suites, including Rust core
  without optional macros. Preserve existing object and compute coverage.
- Extend the Phase 2 required Linux real-NFS CSI lifecycle job to cover runtime
  mounts and transfers, retaining disposable exports, pinned images,
  explicit mount privileges/propagation, bounded readiness waits, failure logs
  and unconditional cleanup. Test fully standalone services without kubelet.
- Cover Rust/Python interoperability, flmrun/custom services and Python sandbox
  volumes, retained-instance rebind, crash recovery, deletion rejection and
  accepted transfer/delete races, plus zero-operation mount GC.
- Missing NFS/mount capability must fail rather than silently skip. Wire the
  result into GitHub's required checks without prerequisite-skip loopholes;
  validate the runner's real mount capability before making it a merge gate.

**Completion checkpoint:** the full standalone NFS workflow passes in GitHub CI,
with cross-SDK integrity, restart, permission and lifecycle evidence. See
[CI verification](FS.md#ci-verification) for scenarios and operational details.

## Deletion contract

Reject if any referencing session is open or any executor still has pending,
active or cleanup-uncertain mount use. Do not retire executors automatically.
Once eligible, persist DELETING; the scheduler rejects allocation/binding for
that status. References can be persisted independently of readiness. The worker
rechecks session/executor use before CSI DeleteVolume, including references
created after the delete request, and retains metadata for uncertain results.
The object-cache transfer service is not a deletion barrier. Active transfers
may race deletion and fail, partly progress or finish; no drain acknowledgment,
transfer consumer registry or prior cache unmount is required. SDK writes are
not automatically retried after ambiguous failures. Cache cleans its stale local
mounts through zero-operation GC and restart reconciliation.

## Verification matrix

<!-- markdownlint-disable MD013 -->

| Case | Required evidence |
| --- | --- |
| Rust core API | CRUD/file methods and typed session/context maps work without agent/sandbox wrappers or macros; update public-struct callers |
| SDK interoperability | Python PUT/Rust GET and Rust PUT/Python GET agree on headers, paths, exact bytes, empty files and SHA-256 |
| Required CI | Rust/Python fast suites plus real Linux NFS CSI integration run and feed the required result; no silent capability skips |
| Existing behavior | Compute/cache without volume configuration and existing object Put/Patch/Get remain unchanged |
| Configured roles | Shared Controller and separate worker/cache-local Node endpoints parse and negotiate matching identity |
| Standalone provisioning | Real NFS Controller integration works without Kubernetes storage resources |
| Create retry | Same name/normalized attributes and internal UUID as CSI name recover one resource after lost replies |
| Public names | All maps and lookups use names; name-based file handles resolve current volumes; old local mount targets never become replacement resources |
| Cache replicas | Any replica serves direct/sandbox-exposed file calls through the configured cache endpoint; mounts and zero-operation GC are independent per replica |
| Session bind | Persist pending use; prepare initial instance/namespace before destinations; all mounts ready before session entry/tasks |
| Session unbind | Tasks/leave hooks finish; remove destinations and last publications before idle; preserve service instance |
| Rebind | Same retained instance accepts a different mount map only after previous cleanup |
| Bind/unbind failure | Roll back partial bind; preserve failed cleanup; block reuse/delete until confirmed |
| Failed leave hook | For volume sessions, failed on_session_leave preserves mounts and cleanup-pending state; no successful unbind or new binding until resolved |
| Runtime support | Host mount helper reviewed; unsupported CRI/remote/WASM mount-update semantics fail explicitly |
| Session context | Typed name-keyed fields persist/decode consistently; no volume authority in common_data |
| Sandbox handles | Reconnect restores the volume map; file methods use volume-level permissions independently of session mount flags |
| Independent handles | Direct put/get work before sandbox creation and after closure |
| Regular-file I/O | Shared VolumeFileHeader in both directions; bounded-memory binary/empty/large transfers; no footer/result wrapper |
| Download integrity | Compare final size/SHA-256 with initial header after EOF and successful gRPC; mismatches/truncation preserve local destination |
| Header validation | Reject missing/duplicate/late headers, invalid digest length and extra bytes; empty files use the empty-content digest |
| Path safety | Reject absolute/traversal/symlink/special paths; resist replacement races |
| Retry behavior | Lost PUT response stays ambiguous; SDK does not blindly repeat writes |
| Mount GC | Each cache.gc.interval pass unmounts zero-operation mounts regardless of volume/session existence; next use remounts |
| Operation guard | Cover prepare/hash/stream/commit/close; cancellation and errors release only after I/O stops; no leak/underflow |
| Acquire versus GC | Atomically reserve/count or mark UNMOUNTING; concurrent use cannot start on a mount selected for cleanup |
| Object GC separation | Volume files persist across session/cache-object GC and are never treated as cached objects |
| Delete rejection | Open sessions, pending binds, mounted executors and unknown cleanup reject without automatic retirement |
| Delete race | Eligibility serializes with new references/binds; accepted deletion need not drain active transfers |
| Cache stale mount | Backend deletion may leave a local mount; zero-operation GC handles it without touching a same-name replacement |
| Node GC/restart | Executor cleanup identity survives record GC/session-ID clearing; unknown workers do not imply unmount |
| Shared writes | Multi-worker ordinary I/O works; applications coordinate overlapping writes |

<!-- markdownlint-enable MD013 -->

## Acceptance and review limits

Use a mock Controller and separate Node endpoints to inject timeouts, lost
replies, cancellation and mount cleanup errors. Compile protocol changes and
align generated clients when implementation starts. Review the durable
session/bind/delete transitions and runtime mount mechanism before integration.

For real acceptance, run Session Manager, object-cache, FEM and supervised NFS
plugins natively on Linux with a disposable export. Provision a volume, upload
through the cache service, consume/update it through flmrun and a sandbox,
unbind and verify worker unmount while the instance survives, then download
through a direct Volume handle. Rebind with different volumes. Reject deletion
while another session/executor uses storage, then accept after cleanup and
exercise an intentionally racing transfer. Verify serving through different
cache replicas and independent local mount GC, permissions,
restart recovery and object-GC separation. Repeat with Kubernetes-hosted control
services to verify deployment independence. Record driver/kernel/NFS/runsc
versions. No live NFS acceptance result is asserted by this document.
