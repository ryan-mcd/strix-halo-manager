# Operator guide

This guide describes the legacy uCore broker and SSH integration. For a standalone container that manages inference through a Podman API, see the [direct Podman instructions](orchestration.md#standalone-target); for an existing Kubernetes cluster, see the [experimental Kubernetes instructions](orchestration.md#kubernetes-target). The kube-play example below is still a legacy broker deployment.


## Kubernetes qualification

The Kubernetes split uses a dedicated Go driver with the namespace workload token. The console uses the private Rust controller, and Bifrost routes inference through the gateway Service. On a Halo node, verify the AMD plugin advertises the approved GPU resource and use the same placement label for the import, verification and inference settings. Prepare the model volume for the configured non-root UID with group and world write disabled. For node-local storage, use a storage class with `WaitForFirstConsumer` and match the volume topology to the approved node. [Split deployment setup](platform-drivers.md#kubernetes-deployment-and-acceptance)

The physical check imported both approved GGUFs into a fresh claim, completed a SmolLM2 Bifrost stream across console Pod replacement, switched to Qwen2.5 3B, and stopped. The evidence records the reproduction commands, OCI manifests, node, storage class and GPU counters. [Physical Halo qualification](evidence/kubernetes-halo-2026-12-09.md)

## Host integration

The patches were prepared for host main `dc295c8900caebf251dd46e5ec94fe1e29438b2a`, with Bifrost 2.6.0. Apply the patches in numeric order in a clean checkout of that revision. Build the uCore image normally. The host’s image build already copies the patched files. If the host already carries the Bifrost lifecycle repair, reconcile the unit hunk with that checkout before building. [Console bridge](../host/0001-strix-manager-bridge.patch) · [ROCm adapters](../host/0002-strix-runtime-adapters.patch) · [Import supervisor](../host/0003-strix-import-cancellation.patch) · [GGUF sidecars and telemetry](../host/0004-strix-gguf-sidecars-telemetry.patch) · [Request outcomes](../host/0005-strix-request-outcomes.patch) · [Local vLLM images](../host/0006-strix-local-vllm-image.patch) · [Backend port reuse](../host/0007-strix-backend-port-reuse.patch) · [ROCm SELinux domain](../host/0008-strix-rocm-device-policy.patch) · [Download retry wording](../host/0009-strix-download-retry-message.patch)

1. On a clean test machine, ensure the normal host provisioning succeeded. The existing unprivileged operator account must have its managed restricted localhost SSH enrollment to the serving account. The serving account retains GPU access, its own user manager and linger. Set up operator linger for autostart of the console. Keep the SSH key and Bifrost keys in their current host account homes.
2. Review and install the linux/amd64 broker binary at `/usr/local/libexec/strix-host`, root-owned and mode 0755. Record its SHA-256 from the build. Install the supplied [host approval](../deploy/host.example.json) at `/etc/strix-manager/host.json`, root-owned and 0644, with a root-owned parent. Copy the reviewed [browser catalog](../deploy/catalog.example.json) to the operator’s `~/.config/strix-manager/catalog.json`, with operator ownership so rootless Podman can label the read-only mount. Broker approval comes only from the root-owned manifest. Set the real operator UID, serving account, serving filesystem path and AMD render node. Set `power_device` to the specific AMD GPU PCI address from the host, or `null` when power is unavailable. Leave the backend port on 8080. Check that the serving account can access `/dev/kfd` before using either ROCm adapter.
3. Review the model license, image digest and device/size limits before approving the example. The selected GGUF weights are approximately 87.24 GiB. Host and RAM size alone do not qualify the example. The browser profile must match the [approved profile](../deploy/profile.example.json) exactly. Introduce new approvals by editing the root-owned files, reviewing the diffs and restarting the affected operator units. Resume live use only after the console sees host availability.
4. As the operator, create two distinct 32-byte random hex files for viewer and operator access, plus a third for the broker channel. Create the broker file at `~/.config/strix-manager/broker-token` (0600) and import the three files as Podman secrets named `strix-viewer`, `strix-operator` and `strix-broker`. Share viewer/operator credentials only with their intended roles. Keep an offline recovery copy. The Podman broker secret and the operator broker file must contain the same value.
5. Import the approved console OCI archive into the operator’s image store. Verify the archive, source revision, release signature and report beforehand. Inspect the registry or local image name and ensure the Quadlet’s full image name and digest resolve to that image with `Pull=never`. Install the two Quadlet files under `~/.config/containers/systemd/` and the broker service under `~/.config/systemd/user/`. Set the actual HTTPS origin in `~/.config/strix-manager/console.env` with no trailing slash.
6. Run `systemctl --user daemon-reload` and `systemctl --user start strix-manager.service`. Verify the status of both operator units. Inspect the effective Podman security options, user namespace, mounts, capabilities, device list and exactly one loopback publication on 8090. Check that SELinux allows broker access through the specific socket. Leave enforcing policy in place and review any denial before granting the minimum access. The checked-in Quadlet uses a shared label for the broker socket directory.
7. Add a private HTTPS reverse proxy to `http://127.0.0.1:8090`. Use an ACL permitting only administration clients. On a Tailscale node with HTTPS enabled, `tailscale serve --bg http://127.0.0.1:8090` is an example. Set `STRIX_ORIGIN` to the resulting HTTPS hostname. On LAN, use a trusted TLS proxy with no public route. Preserve the browser’s Origin header and allow SSE responses to stream. Keep the existing clients on Bifrost. [Tailscale Serve reference](https://tailscale.com/kb/1242/tailscale-serve)

The console maps its dedicated named state volume to the operator’s user namespace through the `:U` mount option. When updating an earlier Quadlet, retain the `strix-manager-state` volume and install both updated files before restarting. [Podman volume ownership reference](https://docs.podman.io/en/latest/markdown/podman-run.1.html)

## Rootless Podman kube play with nginx

As an alternative to the console Quadlet and a separate proxy, [strix-manager.kube.yaml](../deploy/strix-manager.kube.yaml) runs the production console and an unprivileged nginx in one rootless pod. The console listens only on the pod's loopback interface; nginx terminates TLS, and the `kube play` command below explicitly publishes `127.0.0.1:8443` on the host. The host broker service and its existing restricted SSH configuration are still required. Do not run this pod and the console Quadlet against the same state directory. This example has not yet been qualified on the target host.

1. Complete host integration and start `strix-host.service` as above. Load the test console image as described in the README, or edit the pod to reference an approved local image by digest. The nginx image tag is convenient for testing; select, scan and pin an approved digest before a production deployment.
2. As the operator, from the project root, prepare private directories and copy the reviewed catalog and nginx configuration:

   ```sh
   kube_dir="$HOME/.config/strix-manager/kube"
   umask 077
   mkdir -p "$kube_dir"/{state,catalog,credentials,tls,nginx-tmp}
   cp deploy/catalog.example.json "$kube_dir/catalog/catalog.json"
   cp deploy/strix-nginx.conf "$kube_dir/nginx.conf"
   cp deploy/strix-manager.kube.yaml "$kube_dir/pod.yaml"
   ```

   Replace the example catalog with the reviewed catalog for the host. Put distinct 32-byte hex credentials in `credentials/operator` and `credentials/viewer`, and copy the existing broker token to `credentials/broker`; protect all three files with mode 0600. Put a trusted TLS certificate chain in `tls/fullchain.pem` and its private key in `tls/privkey.pem`, with the private key mode 0600. The certificate must cover the browser hostname.
3. Edit `pod.yaml`: replace `/home/REPLACE` with the operator's absolute home directory and `/run/user/REPLACE` with the actual runtime directory, for example `/run/user/1000`. Set `STRIX_ORIGIN` to the exact browser origin, including `https://` and port, without a trailing slash. The default `https://localhost:8443` requires a certificate valid for `localhost`. Podman maps the operator UID/GID to 65532 in the pod so both processes can access their respective private mounts; the console does not mount nginx's TLS directory and nginx does not mount the console credentials or broker socket.
4. On SELinux systems, ensure the dedicated kube directories, nginx configuration and broker socket have appropriate container-accessible labels. Check the broker service still functions after labeling; do not relabel the operator's entire home. Podman distinguishes kube-created host paths from existing bind paths, so review its [kube play SELinux guidance](https://docs.podman.io/en/latest/markdown/podman-kube-play.1.html). Verify labels and any denials on the actual host.
5. Start and inspect the pod:

   ```sh
   podman kube play --publish 127.0.0.1:8443:8443 "$kube_dir/pod.yaml"
   podman pod ps
   podman logs strix-manager-proxy-console
   podman logs strix-manager-proxy-nginx
   ```

   Open the configured HTTPS origin on the host and sign in with the operator or viewer token. Verify the certificate, browser mutations, live updates, broker connectivity and the effective mounts and security options. To stop and remove the pod, run `podman kube down "$kube_dir/pod.yaml"`; the host state directory remains. This command does not install a boot-persistent unit; configure and review a systemd kube unit if automatic startup is required.

The manifest does not publish a host port by itself. The command above explicitly publishes one on loopback; this runtime port mapping is outside static manifest scanning and must be included in deployment review. For LAN or Tailscale access, explicitly choose an appropriate host bind address in the `--publish` option, restrict access to trusted administration clients, and set a matching certificate and `STRIX_ORIGIN`. The example's host-loopback bind is only reachable on the host. As with the Quadlet, the state directory has no enforced 128 MiB quota; it must be provisioned and validated separately.

The supplied state volume has no enforced 128 MiB quota. On the qualification host, rootless Podman rejected a disposable size-limited volume even though the backing XFS mount reported project quotas. A storage administrator needs to provision and validate a persistent limit before the hard-budget qualification can pass. [Qualification result](../out/chain/state-volume-quota.txt)

One possible provisioned alternative is an administrator-managed XFS project quota on a dedicated state directory. This procedure has not been qualified on the target and requires privileged storage administration; it does not grant the console or broker quota-management privileges. Before touching the deployed volume, test it on a disposable directory on the same XFS filesystem:

1. Confirm that project-quota accounting **and enforcement** are enabled on the intended XFS mount with `xfs_quota -x -c 'state -p' MOUNTPOINT`. The storage administrator must allocate a nonzero project ID that does not conflict with any other project or Podman-managed volume on that filesystem; project ID zero is not enforced. Use an empty dedicated directory owned by the operator, with no symlinks or nested mounts. Record its absolute path, the XFS mountpoint and the allocated numeric project ID. For the commands below, use paths without whitespace or XFS command metacharacters.
2. With those values substituted as `STATE_DIR`, `XFS_MOUNT` and `PROJECT_ID`, the administrator can assign the directory tree and its 128 MiB hard block limit using the XFS quota tools:

   ```sh
   xfs_quota -x -c "project -s -p $STATE_DIR $PROJECT_ID" "$XFS_MOUNT"
   xfs_quota -x -c "limit -p bhard=128m $PROJECT_ID" "$XFS_MOUNT"
   xfs_quota -x -c "project -c -p $STATE_DIR $PROJECT_ID" "$XFS_MOUNT"
   xfs_quota -x -c 'report -p -b -n' "$XFS_MOUNT"
   ```

   Check the report for the selected ID and hard limit, and investigate any output from the tree check. Project limits are filesystem-wide: reusing an ID or choosing the wrong directory can affect other workloads. See the [XFS quota manual](https://man7.org/linux/man-pages/man8/xfs_quota.8.html) and [Podman's project-ID guidance](https://docs.podman.io/en/latest/markdown/podman-volume-create.1.html).
3. In a disposable deployment, replace the named-volume mount in the console Quadlet with the dedicated absolute directory mounted at `/state`, preserving `:Z,U` and the container's existing user mapping. Verify SELinux confinement and that the database, WAL, shared-memory file and any other state all reside inside that directory. Fill only the disposable directory with real allocated data, verify that the aggregate cannot exceed the limit while the backing filesystem has ample free space, remove the test data, and verify SQLite recovery. Repeat after a reboot and record the quota report and test results.
4. Only after that test succeeds should an administrator plan migration of existing state. Stop the console, retain a verified backup outside the new quota, migrate and check ownership and SQLite integrity, then start the console and verify the effective mount and quota. Keep the original volume until recovery has been verified. Do not mark the hard-budget qualification as passed on the basis of the database size limit or the quota configuration alone.

## Browser walkthrough

1. Sign in with the operator token. Overview reports backend identity and gateway reachability separately. Equivalent viewer access is read-only.
2. Open **Library**. Review the source revision, selected quantization, format and bytes. For an approved Hub manifest, **Verify and import** downloads the exact GGUF variant or safetensors snapshot. For locally prepared media, stage the approved [runtime bundle](runtimes.md), then register and verify it in the browser. The verified import action hashes files before recording them as present. In the split Podman deployment, an import can run for up to 12 hours. If a Hub connection drops, Strix can resume from the last byte it saved within the same job when the server supports byte ranges. A new job reuses a previously published revision by verifying its files again. Use **Cancel** in Recent jobs for queued jobs or an active import. A completed verification may win the race with cancellation.
3. Open **Run a model**. Choose either model or runtime first, enter the approved profile name and alias, and use **Preview** to check artifact and KV estimates, current workload, and compatibility. Save, stage and activate. On a switch from an existing backend, first quiesce and stop Bifrost from the serving account. The broker checks for zero observed work before unloading. Verify Bifrost returns on install, and use a scoped Bifrost client key with model `local/<alias>` to test the request path.
4. Open **Compare**. Run the fixed benchmark while the endpoint is ready and idle. Compare only runs with suitable tokenizers and conditions. Expanding the runtime registration area adds a reviewed manifest through the public API, with parameters generated from the declaration. See the extension JSON files for a safe simulation exercise.

## Recovery and backup

In split Podman and Kubernetes deployments, use **Delete model** in **Library** to remove the selected revision, its managed files, and its saved profiles. Stop the revision first if it is running. Kubernetes requires an approved revision and an idle model volume. To restore a revision, add it again from Hugging Face or register its manifest and import from the original source.

On a switch failure, open **View job log** in Overview to see the recorded phases, failure and recovery outcome. Failed operations also have a log button in **Recent jobs**. The console records timestamps and fixed event codes. For deeper diagnosis use the serving account’s local `journalctl --user -u ai-box-llama.service` and Bifrost journal, which may contain private material. Resume a previous approved profile from **Roll back**. If the console lost communication during a job, compare observed host state with the desired profile before retrying or using the existing Cockpit/ai-box tools. The inference service is owned by the serving user manager and can outlive console or browser shutdown.

For a consistent SQLite copy, run `strix-manager backup SOURCE DESTINATION` as a user who can read the database, with a fresh private destination on a separate disk. Treat the file as private operational metadata. Test the copy with `sqlite3 DESTINATION 'PRAGMA integrity_check'`. To restore, stop the console, retain a copy of the current database and WAL/SHM if present, install the verified backup as `console.sqlite` with the console state volume’s owner and modes, remove the old WAL/SHM from the restored location, then start the console. Restore artifacts and admin approval separately, reconcile the actual host state, and repeat a health probe.
