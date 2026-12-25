# NVIDIA_OC

NVIDIA_OC is a simple Rust CLI tool designed to overclock NVIDIA GPUs on Linux. This tool was developed to support both X11 and Wayland environments, addressing a gap in existing overclocking tools that only support X11.

## Example Usage

To set the overclock parameters for your NVIDIA GPU, use the following command:

```bash
./nvidia_oc set --index 0 --power-limit 200000 --freq-offset 160 --mem-offset 850 --min-clock 0 --max-clock 2000
```

### P0-only offsets

Use `--p0-only` with `--freq-offset`, `--mem-offset`, or both to request offsets for P0, the highest performance state. The GPU can still switch between P-states.

```bash
./nvidia_oc set --index 0 --p0-only --freq-offset 100
```

The tool checks both requested offsets against the driver's P0 ranges before writing. After each write, it checks that NVML reports the requested P0 value and unchanged offsets in the other supported states. If a write or verification fails, the tool attempts to restore the P0 offsets it changed and reports any rollback failure. It never retries with a global offset.

Some [NVIDIA drivers have been reported to apply P0 writes across all states](https://forums.developer.nvidia.com/t/318332). Verification depends on accurate driver readback. A driver that changes other states may also prevent full restoration.

Power limits, clock locks, and target temperature apply to the whole GPU. Set them in a separate command. For JSON configuration, add `"p0Only": true` alongside the offsets for the desired GPU. Unknown configuration keys now cause an error so a typo cannot silently select global offsets.

## Run on Startup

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
