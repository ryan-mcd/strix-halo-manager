---
type: Reference
title: Model import and approval
description: How Strix Manager pins, verifies, and approves public GGUF downloads and administrator-prepared model files.
tags: [models, hugging-face, gguf, approval]
generated: {by: codex/gpt-6, at: "2026-12-10T11:53:10Z"}
sources:
  - id: hub-client
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/src/hub.rs
    title: Pinned Hub downloads and shard discovery
  - id: import-driver
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/platform-drivers.md#podman-console-cutover
    title: Artifact and approval handling by the Podman driver
  - id: model-schema
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/schemas/model.v1.json
    title: Model manifest schema
  - id: podman-library
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/podman-poc.md#start
    title: Model Library procedure and limits
  - id: kube-approval
    resource: https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/quick-start.md#prepare-the-cluster-resources
    title: Kubernetes catalog, import approval, and admission guard setup
---

# Public Hugging Face discovery

The [Podman driver](podman.md) exposes discovery when the administrator enables `operator_hub_gguf` and configures a trusted Hub CA bundle. In **Library**, enter a public `owner/repository` and select a file or shard set. **Add and download** creates a profile for the configured GGUF runtime and queues an import. Activate the profile after the import succeeds.[^import-driver][^podman-library]

The service pins the Hub commit and rechecks the selected path against metadata for that commit. A standard numbered split, such as `model-00001-of-00002.gguf` and `model-00002-of-00002.gguf`, appears as one selection identified by the first shard. Each shard must be present and have a published LFS size and SHA-256. The limit is 128 files and 160 GiB per model. The importer checks the files and publishes the verified revision atomically. At activation, the driver passes the first shard to llama.cpp, which loads the remaining shards from the same directory.[^hub-client][^podman-library]

Discovery covers public GGUF downloads for the configured llama.cpp runtime. Administrator-approved imports handle prepared offline bundles, including the Strata packs. Hash verification establishes file identity. Check runtime compatibility, the exact approval, and available memory before activation.[^model-schema][^podman-library]

# Approved plans and offline imports

A plan combines an exact model revision, runtime revision, and profile settings. The model declares paths, byte lengths, SHA-256 hashes, and file roles. The runtime determines how files are mounted and launched. Stage offline files under `<model-id>/<revision>/` in the configured offline source and import them through the console. On [Kubernetes](kubernetes.md), put the exact plan in the driver configuration, the import approval ConfigMap, and the independently administered admission guard. Publish the model and runtime entries in the controller catalog so the operator can select them.[^model-schema][^import-driver][^kube-approval]

See [inference runtimes](runtimes.md) for the formats and tested pairings.

[^hub-client]: [Pinned Hub downloads and shard discovery](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/src/hub.rs)
[^import-driver]: [Artifact and approval handling by the Podman driver](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/platform-drivers.md#podman-console-cutover)
[^model-schema]: [Model manifest schema](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/schemas/model.v1.json)
[^podman-library]: [Model Library procedure and limits](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/podman-poc.md#start)
[^kube-approval]: [Kubernetes catalog, import approval, and admission guard setup](https://github.com/ryan-mcd/strix-halo-manager/blob/da13e05c278686171a552c012ff69c26374108b8/docs/quick-start.md#prepare-the-cluster-resources)
