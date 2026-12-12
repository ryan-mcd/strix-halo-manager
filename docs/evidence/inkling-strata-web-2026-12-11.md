# Add 8-bit Inkling 2 Mini to Strata in the web console

This walkthrough uses an operator account in Strix Manager and the **Strata Inkling HIP** runtime on AMD Strix Halo (`gfx1151`). The preset downloads `Inkling-2-Mini-UD-Q8_K_XL.gguf` from `unsloth/Inkling-2-Mini-GGUF`. The file is 22,867,452,896 bytes, shown as **21.3 GiB** in the Library. Its SHA-256 is `2da51788d43a17e1f033bec420fa83ba9cb87ac1f0130dc9135a4d2ed2678b68`. [Pinned Hugging Face file](https://huggingface.co/unsloth/Inkling-2-Mini-GGUF/blob/8078d149286eec7193795413b9e0643da6d11fa1/Inkling-2-Mini-UD-Q8_K_XL.gguf) · [Model manifest](../../fixtures/strata-inkling.model.json)

## Before you start

Get the full provider image reference from your administrator. It has the form `registry/repository@sha256:…`. The deployment needs the Strata Inkling provider image, the runtime configured in the controller, and the exact plan approved in the driver. It also needs access to Hugging Face and space for the download. The browser steps below install and verify the weights after that preparation. [Provider build inputs](../../scripts/stage-strata-inkling-provider.sh) · [Strata Control release](https://github.com/Niko1221/Strata/releases/tag/v0.2.29) · [Strata Inkling HIP release](https://github.com/Niko1221/Strata/releases/tag/v0.2.25)

## Browser steps

### 1. Open the Inkling preset

Sign in as an operator and open **Runtimes**. Under **Configure Strata Inkling 2 Mini**, paste the complete image reference into **Inkling provider OCI digest**. Click **Configure Inkling 2 Mini**.

![Runtimes page with the provider digest pasted into the Strata Inkling preset](inkling-strata-web/01-strata-preset.png)

### 2. Check and save the profile

Scroll to **Runtime profile**. Leave the profile name and API alias as `inkling-2-mini-ud-q8_k_xl`. This run uses a **2,048-token context** and a **48 GiB memory limit**. Click **Check configuration**. When Runtime says **Configured** and Exact plan says **Driver approved**, click **Save approved profile**.

If the console shows **Administrator configuration required** or **Awaiting driver approval**, click **Export approval** and give the downloaded JSON to the deployment administrator. Once the administrator has loaded the plan and made the image available to the provider, check the configuration again. Editing the alias or settings changes the exact plan that needs approval. [Podman approval procedure](../runtimes.md#install-on-rootless-podman)

![Runtime profile with the defaults and the enabled Save approved profile button](inkling-strata-web/02-approved-profile.png)

### 3. Download and verify the weights

Open **Library**. On the **Inkling 2 Mini UD-Q8_K_XL** card, click **Verify and import**. Select the adjacent **?** for the explanation. Strix downloads the file from the pinned Hugging Face revision and checks the exact file size and SHA-256 against the manifest.

![Library card showing the file size, the import button and the SHA-256 verification tooltip](inkling-strata-web/03-verification-tooltip.png)

Open **Overview** and scroll to **Recent jobs** to check the import state. Once the job succeeds, return to **Library** and look for **Verified** on the model card.

![Recent jobs showing the browser-triggered import in the fetching phase](inkling-strata-web/04-import-job.png)

![The Inkling GGUF in the Library with Verified status](inkling-strata-web/05-verified-model.png)

### 4. Activate the Strata profile

Open **Run a model**. Under **Saved profiles**, select **Activate** on `inkling-2-mini-ud-q8_k_xl`. In **Overview**, wait for the green **ready** badge. The Deployment panel shows **Inkling 2 Mini UD-Q8_K_XL**, **Strata Inkling HIP**, and the API alias.

![The saved Inkling profile and its Activate button](inkling-strata-web/06-activate-profile.png)

![Overview showing the Inkling profile ready on Strata HIP](inkling-strata-web/07-strata-ready.png)

## What the test verified

On December 11, 2026, Chromium configured the profile, imported the model, and activated it in a disposable rootless Podman deployment on a physical Strix Halo host. The import took **27 minutes 19 seconds** from click to success. An independent SHA-256 calculation matched the pinned manifest. Activation took **28 seconds**, including preparation and the readiness check. The container applied the 48 GiB memory limit and the confined ROCm process label. Strata logged HIP GPU kernels loading the pinned GGUF.

A separate browser request to `/v1/models` returned HTTP 200 and listed `inkling-2-mini-ud-q8_k_xl`. The gateway also returned HTTP 200 from `/v1/chat/completions` and generated `Copper owl` for the prompt “Reply with exactly these two words: Copper owl”.

The runtime, model, and profile status were visible at each step. The Operator needed the full provider image reference and an administrator-approved plan before **Save approved profile** became available. **Recent jobs** reported `fetching` throughout the transfer. The console displayed the model's total size in the Library and provided no bytes-transferred count or estimated finish time.
