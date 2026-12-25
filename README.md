# NVIDIA_OC

NVIDIA_OC tunes NVIDIA GPUs on Linux using NVML. It includes a command-line tool and an optional GPUI desktop app for X11 and Wayland.

## Desktop app

[![NVIDIA_OC in dark mode with live graphs and four pending tuning changes](docs/tuning.png)](docs/walkthrough.mp4?raw=true)

[Watch the 58-second walkthrough](docs/walkthrough.mp4?raw=true) to see both themes, clock locks, keyboard confirmation, GPU switching and JSON profiles in demo mode.

Build with stable Rust, pkg-config, the development libraries for Fontconfig, XCB, xkbcommon and xkbcommon-x11, and a Vulkan-capable graphics stack. On NixOS, run `nix-shell` in the repository first.

```bash
cargo build --features gui
./target/debug/nvidia_oc_gui
```

The build produces the original CLI (`nvidia_oc`), a desktop app (`nvidia_oc_gui`) and a GPU writer (`nvidia_oc_apply`). Keep the desktop app and writer from the same build together in one directory. The desktop looks for the writer beside its own executable.

Run the desktop app as your own user. Both modes refuse root, mismatched real and effective IDs, and launches marked by `sudo`, `doas` or `pkexec`. Profile and theme files are written with the desktop account’s permissions.

For **Apply changes** and **Clear lock…**, the desktop starts `sudo` if installed, otherwise `doas`. Keep the terminal open for authorization prompts. You can choose a specific helper with `--auth sudo`, `--auth doas` or [`--auth pkexec`](#delegated-access). For example, run `./target/debug/nvidia_oc_gui --auth doas` to use `doas` even when `sudo` is installed. A missing helper or denied request stops that operation without retrying through another helper.

To cancel authorization, press Escape in the app or cancel at the prompt. During Apply, Ctrl+C in the terminal interrupts the foreground request and keeps the desktop open. Escape requests an interrupt on systems that support Linux process file descriptors. If the helper cannot be interrupted, cancel at the prompt. The app waits for the result because some changes may already have reached the GPU.

To explore the controls with two simulated GPUs and no hardware access, run
`./target/debug/nvidia_oc_gui --demo`.

Demo mode saves separate JSON profiles under a top-level `demo` key. The file picker suggests `nvidia_oc.demo.json`. Demo mode refuses to load or overwrite a live profile, including one selected with `--file`. The live desktop and startup CLI reject demo profiles. Use a separate path for each mode.

- Use the moon or sun in the toolbar to switch themes. The app starts with your desktop appearance and saves your choice separately from GPU profiles in `$XDG_CONFIG_HOME/nvidia_oc/theme` (by default `~/.config/nvidia_oc/theme`).
- Select a GPU to see its temperature, clocks, power draw and load. Each GPU keeps its own draft. The live desktop requires a readable GPU UUID and checks it against the index when sampling and reading back changes.
- Drag a slider or click its value and type a number. Press Enter to accept, Escape to cancel or use the arrow keys for fine adjustments. Power is shown in watts and stored in milliwatts. The power slider uses the configured limit. If the driver only reports the effective cap at startup, the slider starts disabled and **Save** preserves any existing power limit.
- **Clock locks** sets a minimum and maximum for the core and memory independently. NVML does not report existing lock ranges. The switches track locks requested in this session. Turning off an applied switch and applying again clears the GPU’s current lock for that clock, even if another app has replaced it. The app asks for confirmation before clearing a hardware lock.
- **Revert** discards pending edits. **Apply changes** sends settings you enter or load even when they match the displayed values. Editing either clock limit sends both ends of that range. This lets you restore a setting changed by another app.
- **Save** updates the selected GPU’s profile with the values in the draft. It keeps existing clock ranges and other settings missing from the draft, along with all other GPU entries. Clearing a hardware lock does not delete the saved range. To omit that range, save to a new file or remove both limits from the JSON. **Load** stages the selected GPU’s settings for review. To use one file without a desktop file picker, run `./target/debug/nvidia_oc_gui --file ./profile.json`.

When an offset, power limit or temperature target is unavailable or outside the supported range, Save skips the unedited value and preserves any existing entry. Load checks every supplied setting, so an existing profile may still need editing before it can be loaded on this GPU.

Save checks the combined clock ranges before replacing the file. If the driver cannot report a maximum, the app uses a fallback of 4000 MHz for the core or 16000 MHz for memory. In that case, validation cannot confirm the GPU’s actual maximum. If a range is incomplete, reversed or outside the app’s limits, set a valid range in the draft or correct the JSON.

Desktop profiles must be regular files. Load and Save follow symbolic links and reject named pipes. Save preserves the existing file’s owner, group, permissions and POSIX access ACL. If it cannot preserve those settings, the replacement would change the SELinux label, or the file has multiple hard links, choose a separate file. The app uses an advisory directory lock and rechecks the profile before replacing it. Only writers that honor the same lock are serialized. Avoid editing the file in another tool during a save because a change after the final check can be overwritten.

Driver support varies. A reported range does not guarantee stability. Make small changes and check the result. NVML applies settings in sequence, so a failed operation can leave earlier changes in place. After a partial failure, **Revert** discards pending edits and keeps confirmed changes visible. The app uses the driver’s readback when available and keeps the last confirmed write otherwise.

If the writer stops during an offset, power or temperature change and the driver cannot read it back, the app marks the value **Unverified**. After **Revert**, **Save** skips that setting while it remains unverified, keeping any existing profile value. Enter or load a value to include it again. For clocks, **Lock unverified** stays visible after **Revert**. Verify the GPU and either apply the desired range again or use **Clear lock…** after reverting the draft.

The app stays open while Apply runs. If a session ends with a lock still active, reopen **Clock locks**, verify the GPU and choose **Clear lock…** beside the affected clock. This leaves pending edits unapplied. For terminal recovery with the desktop build, check the index and full UUID with `nvidia-smi --query-gpu=index,uuid --format=csv`. In the example below, replace `GPU-EXAMPLE` with GPU 0’s full UUID. Use `--reset-mem-clock` instead for the memory lock. The writer emits JSON progress reports and clears the lock without a confirmation dialog. The CLI-only build has no reset command.

```bash
sudo ./target/debug/nvidia_oc_apply clear --index 0 --uuid GPU-EXAMPLE --reset-clock
```

### Delegated access

Keep the desktop out of all elevation and cross-account grants. Review wildcard rules before installing the new executables. Install the matching desktop and writer together in an administrator-controlled directory before delegating access. Rules for the exact `nvidia_oc` executable do not cover either new binary.

The writer requires root and never requests elevation itself. Its `set` command accepts settings only. Its `clear` command only removes locks. A draft that does both uses `apply-with-reset`, which applies the settings first and then clears the requested locks. Clearing a lock affects the GPU even if a different application set it. For `sudo` or `doas`, restrict the grant to the writer’s absolute path and the complete argument list, including the operation, GPU index, full UUID, clock domain and values.

The writer verifies the UUID on the selected NVML device before writing. If the mapping changes, reopen the desktop, check the new mapping and update the grants for that GPU. The original CLI and JSON profiles still use indices. Verify their mapping after driver or hardware changes before loading or applying them.

PolicyKit is opt-in. To use `./target/debug/nvidia_oc_gui --auth pkexec`, an administrator must also configure `/etc/nvidia_oc-pkexec.json`. Use a regular file owned by root with mode `0600`. The writer rejects symbolic links and files writable by the group or others. It checks the invoking UID supplied by `pkexec` and the complete argument list on every request, even if PolicyKit remembers a previous authorization. Missing or invalid rules deny the request.

**Plan recovery for multi-setting requests.** After a partial failure, **Apply changes** sends only pending edits. For example, if the core offset succeeds and the memory offset fails, the retry requests only the memory offset. An exact grant for both offsets together does not authorize that smaller request.

If it is safe to repeat the whole request, choose **Restage full batch** before editing, loading a profile or reverting. This restores the original values for review without writing to the GPU. Check any unverified results first. **Apply changes** requests authorization again and repeats completed writes. The app asks for confirmation again if the batch includes a reset. If repeating the batch would be unsafe, use a separately authorized request or ask an administrator to finish the remaining changes.

**To retry a reset on its own**, check the reset result first. For example, if the power limit succeeds, it stays applied even if the core lock reset fails.

- If the writer reports a rejection or its complete report shows the reset never started, the reset remains pending. With no other edits, **Apply changes** sends only `clear`.
- If the reset started without a confirmed result, or the writer’s output was incomplete, check for **Lock unverified**. Verify the GPU and use **Clear lock…** if the lock still needs to be removed. **Apply changes** does not retry an unverified reset automatically.

Both recovery paths require permission for a standalone clear under the selected helper. A combined grant alone does not provide it.

Replace `GPU-EXAMPLE` with the full UUID in both entries. The example below lets UID 1000 apply a 220 W limit and clear the core lock on GPU 0 together. The second entry permits the remaining clear independently, even outside recovery. Include it only if the user may clear that lock at any time. Each array is a complete request in argument order, without the executable name.

```json
{
  "1000": [
    ["apply-with-reset", "--index", "0", "--uuid", "GPU-EXAMPLE", "--power-limit", "220000", "--reset-clock"],
    ["clear", "--index", "0", "--uuid", "GPU-EXAMPLE", "--reset-clock"]
  ]
}
```

Use direct `pkexec` invocation of the writer. Keep the PolicyKit rule specific to the installed writer and avoid retained authorization. The JSON file applies only to `pkexec`. Check any separate `sudo` or `doas` grants for the same account.

## Command-line example

The examples use the default Cargo debug binary from the repository root. The desktop build above creates it, or you can run `cargo build` for the CLI alone. Check the GPU index and adjust the example values for your hardware before applying them.

```bash
./target/debug/nvidia_oc set --index 0 --power-limit 200000 --freq-offset 160 --mem-offset 850 --min-clock 0 --max-clock 2000
```

The CLI looks for `sudo`, then `doas`, then `pkexec` and uses the first one it finds. If your account uses `doas` and `sudo` is also installed, choose `doas` explicitly. The first example sets a power limit through the CLI. The second requires the desktop build and clears GPU 0’s current core lock. Replace `GPU-EXAMPLE` with the full UUID from `nvidia-smi --query-gpu=index,uuid --format=csv`.

```bash
doas ./target/debug/nvidia_oc set --index 0 --power-limit 200000
doas ./target/debug/nvidia_oc_apply clear --index 0 --uuid GPU-EXAMPLE --reset-clock
```

### P0-only offsets

Desktop offsets apply to all performance states. Use the CLI for P0-only profiles. The desktop app refuses to load or overwrite a P0-only entry for the selected GPU.

Use `--p0-only` with `--freq-offset`, `--mem-offset`, or both to request offsets for P0, the highest performance state. The GPU can still switch between P-states.

```bash
./target/debug/nvidia_oc set --index 0 --p0-only --freq-offset 100
```

The tool checks both requested offsets against the driver's P0 ranges before writing. After each write, it checks that NVML reports the requested P0 value and unchanged offsets in the other supported states. If a write or verification fails, the tool attempts to restore the P0 offsets it changed and reports any rollback failure. It never retries with a global offset.

Some [NVIDIA drivers have been reported to apply P0 writes across all states](https://forums.developer.nvidia.com/t/318332). Verification depends on accurate driver readback. A driver that changes other states may also prevent full restoration.

Power limits, clock locks, and target temperature apply to the whole GPU. Set them in a separate command. For JSON configuration, add `"p0Only": true` alongside the offsets for the desired GPU. Unknown configuration keys now cause an error so a typo cannot silently select global offsets.

## Run on Startup

### Check existing JSON profiles before upgrading

When applying a startup JSON profile, the CLI skips any core or memory clock range missing one endpoint and warns you which GPU and range it skipped. It still applies the other settings on that GPU and on other GPUs, as older versions did. If skipping incomplete ranges leaves nothing to apply, the command fails before requesting elevation or accessing a GPU.

The offline `check` command flags incomplete ranges as errors so you can find and repair them. Both commands reject reversed ranges, zero maximums and clock settings combined with P0-only offsets before any writes. The example service below uses explicit `set` arguments and does not read a profile.

Before replacing the installed binary, run the new build against each startup profile. Do this even if desktop Save succeeded, since Save can leave incomplete clock pairs on other GPUs untouched. The following command checks the default path. Substitute the actual path if your service uses `--file`.

```bash
./target/debug/nvidia_oc --file /etc/nvidia_oc.json check
```

The check uses the startup parser without requesting elevation or accessing a GPU. It verifies the file format and setting combinations. It cannot verify device availability, driver support or hardware limits. You can pipe a profile into `nvidia_oc --file /dev/stdin check`. To apply a profile that requires elevation, save it to a regular file first so the authorized process can reopen it.

For each reported GPU, supply both `minClock` and `maxClock` or remove both. Do the same for `minMemClock` and `maxMemClock`. The maximum must be positive and at least the minimum. Run the check again and confirm that it succeeds before switching the service to the new binary.

### Set up the systemd service

To ensure NVIDIA_OC runs on startup, follow these steps:

1. Download the binary file from the [latest release](https://github.com/Dreaming-Codes/nvidia_oc/releases/).
2. Store the binary file in a secure location.
3. Create a systemd service file at `/etc/systemd/system/nvidia_oc.service` with the following content:

```service
[Unit]
Description=NVIDIA Overclocking Service
After=network.target

[Service]
ExecStart=[path_to_binary]/nvidia_oc set --index 0 --power-limit 200000 --freq-offset 160 --mem-offset 850 --min-clock 0 --max-clock 2000
User=root
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

Replace `[path_to_binary]` with the actual path where the binary is stored.

To create this file, you can run:

```bash
sudo nano /etc/systemd/system/nvidia_oc.service
```

Paste the content above, then press `Ctrl + X`, `Y` to confirm saving, and `Enter` to confirm the file path.

4. Reload the systemd manager configuration:

```bash
sudo systemctl daemon-reload
```

5. Enable and start the service immediately:

```bash
sudo systemctl enable --now nvidia_oc
```

## Funding

This application is completely free, and I do not earn any money from your usage of it. If you would like to support my work, donations via PayPal or GitHub Sponsors are greatly appreciated.

- **PayPal:** [Donate via PayPal](https://paypal.me/dreamingcodes)
- **GitHub Sponsors:** [Sponsor on GitHub](https://github.com/sponsors/Dreaming-Codes)

Thank you for your support!
