# Save runtime configurations in the console

The deployment owner installs the manager and drivers and configures storage, GPU access, network access, and credentials. On Kubernetes they also install the admission webhook. An operator is a user signed in with the console's operator token. Once the deployment is installed, the operator can register and save a supported model, image, and settings from **Runtimes**.

1. Resolve image tags to digests in the console. Let operators use the project's runtime repositories and reuse an image the deployment already trusts for the same adapter. Keep pre-existing exact approvals available for deployments with their own images.
2. Validate and persist new plans in the platform driver's private journal. The controller saves the catalog entries after the driver accepts the plan. Identical retries reuse the same approval and conflicting revisions are rejected.
3. Generate Kubernetes resources from the same typed plan used by the Podman driver. Attach the plan to dynamic resources so the admission webhook can independently validate it, rebuild the expected resource, and compare all settings. Keep the worker image, mounting paths, service account, and GPU access tied to the deployment configuration.
4. Let the operator save directly from **Runtimes**. Keep JSON import and export for existing configurations and portability. Import and verification remain in **Library**, and activation remains in **Run a model**.
5. Exercise browser save, verification, and activation on each platform. Test that a restart retains approvals and that the driver and Kubernetes admission reject altered plans and unsupported images.
