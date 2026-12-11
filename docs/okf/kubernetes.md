---
type: Playbook
title: Kubernetes deployment
description: How an existing cluster runs the split deployment with independent admission, GPU placement, and model storage.
tags: [deployment, kubernetes, admission, storage]
generated: {by: codex/gpt-6, at: "2026-12-10T11:53:10Z"}
sources:
  - id: quick-start
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/quick-start.md#kubernetes
    title: Kubernetes quick start
  - id: cluster-driver
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/platform-drivers.md#kubernetes-deployment-and-acceptance
    title: Driver deployment, transport profiles, and acceptance
  - id: halo-run
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/evidence/kubernetes-halo-2026-12-09.md
    title: Single-node Kubernetes hardware evidence
---

# Cluster prerequisites and rollout

1. Confirm the target context and that the approved node advertises the configured GPU resource. The example uses `amd.com/gpu`. Configure placement and model-volume topology together.[^quick-start]
2. Render `kubectl kustomize deploy/kubernetes` for manual TLS or use one of the overlays below. Fill in pinned images, Service and PVC identities, storage settings, credentials, and the exact [approved plans](model-import.md). Keep controller state and the driver journal on separate claims. The driver can use an existing model claim or request one through an administrator-approved storage class. Offline imports use a separate source claim.[^quick-start][^cluster-driver]
3. Install the independent admission Service and fail-closed webhook, then scoped RBAC and NetworkPolicies. With the driver service account, dry-run an approved template and a changed one before starting the app Deployments. Keep the driver plan and independently administered guard policy aligned.[^quick-start][^cluster-driver]
4. Route the browser's HTTPS origin through an ingress or reverse proxy to `strix-console:8090` and send inference traffic to `strix-gateway:8081`. Review the NetworkPolicy peer selectors for both routes.[^quick-start][^cluster-driver]

# Private API transport and admission

The Kubernetes API server calls `strix-admission.strix-system.svc` over HTTPS to validate workload requests made by the Strix driver service account. Its trust comes from the webhook's `caBundle`, which must match the serving certificate issuer. Browser TLS termination at ingress is separate from admission and the two private API links.[^cluster-driver]

| Profile | Console to controller and controller to driver | API server to admission webhook |
| --- | --- | --- |
| Manual TLS | Administrator-provisioned HTTPS and TLS gRPC certificates and CA bundles. | Administrator-provisioned HTTPS certificate and `caBundle`. |
| `managed-tls` | cert-manager issues the serving certificates. trust-manager distributes the client CA bundles. | cert-manager issues the certificate and cainjector populates `caBundle`. |
| `istio` | HTTP and cleartext HTTP/2 gRPC at the application listeners. Istio sidecars enforce mTLS and caller identity between Pods. Apply the mesh policies before starting these listeners. | Independently trusted HTTPS with a cert-manager certificate and cainjector. |

The private APIs still require distinct bearer credentials in every profile. For the mesh profile, check sidecar injection and verify that unauthorized mesh identities and non-mesh clients cannot access the private APIs.[^cluster-driver]

# Evidence

The December 9 run used physical Strix Halo hardware on a disposable single-node kind cluster with the AMD device plugin and a static node-local PV. It recorded Vulkan streaming for SmolLM2 and Qwen2.5 3B, an active stream surviving a console restart, and Stop retaining verified artifacts on the claim. Dynamic provisioners, multi-node placement, and deployment-specific network isolation remain separate qualification work.[^halo-run]

The later Strata Qwen4 hardware results and exact provider pairing are summarized under [inference runtimes](runtimes.md).

[^quick-start]: [Kubernetes quick start](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/quick-start.md#kubernetes)
[^cluster-driver]: [Driver deployment, transport profiles, and acceptance](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/platform-drivers.md#kubernetes-deployment-and-acceptance)
[^halo-run]: [Single-node Kubernetes hardware evidence](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/evidence/kubernetes-halo-2026-12-09.md)
