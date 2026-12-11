---
okf_version: "0.3"
title: Strix Manager
description: Use this bundle to understand how Strix Manager deploys, imports, runs, and qualifies models on Strix Halo.
---

# System and deployment

- [Architecture and ownership](architecture.md) — How the console, controller, gateway, and platform drivers divide responsibility.
- [Rootless Podman deployment](podman.md) — How to prepare and start the editable kube-play deployment on one Linux host.
- [Kubernetes deployment](kubernetes.md) — How an existing cluster runs the split deployment with independent admission, GPU placement, and model storage.

# Models and operation

- [Model import and approval](model-import.md) — How Strix Manager pins, verifies, and approves public GGUF downloads and administrator-prepared model files.
- [Inference runtimes](runtimes.md) — Which artifact formats the adapters use and which model and platform combinations have hardware evidence.
- [Console and inference APIs](api.md) — How to sign in, observe jobs, and verify a served model through the inference gateway.

# Build and release

- [CI, test images, and release policy](release.md) — How GitHub builds test images, publishes them to GHCR, and checks candidates for production promotion.

# Source revision and updates

Concept sources cite the repository snapshot at `da13e05c278686171a552c012ff69c26374108b8`. Use the runbooks for installation and the evidence records for the exact tested model, image digests, and platform conditions. For work on a newer revision, compare the checked-out implementation with the cited sources before relying on a procedure or version. Record meaningful changes in the bundle log. [Update log](log.md) · [Open Knowledge Format v0.3 specification](https://github.com/open-knowledge-format/open-knowledge-format/blob/main/SPEC.md)
