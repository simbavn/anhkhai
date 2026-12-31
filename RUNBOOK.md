# Runbook: boot Google image + Clash of Clans acceptance

Target image: `system-images;android-35;google_apis;x86_64` rev 9
(`x86_64-35_r09.zip`, SHA-1 `0103e6dab21290c4b9d16550a3ce99476f884eef`
from dl.google.com). It carries `libndk_translation` (arm64-v8a in
abilist) and Google Play services; use it as-is under the SDK license.

## 1. Preflight (automated)

```sh
scripts/preflight.sh
```

Checks /dev/kvm writable, vmx/svm flags, /dev/dri render node, Vulkan
ICD, libEGL/libGLESv2, image files present, zip SHA-1, disk/RAM.
On the current dev host this FAILS (no /dev/kvm, no /dev/dri, no ICD,
no EGL/GLES): the guest cannot boot there. That is the known stop point.

## 2. Get the image (automated)

```sh
mkdir -p images/google-35
curl -L -o images/x86_64-35_r09.zip \
  https://dl.google.com/android/repository/sys-img/google_apis/x86_64-35_r09.zip
echo "0103e6dab21290c4b9d16550a3ce99476f884eef  images/x86_64-35_r09.zip" | sha1sum -c -
unzip -o images/x86_64-35_r09.zip -d images/google-35
truncate -s 8G images/google-35/userdata.img   # sparse, first boot formats /data
```

## 3. Run (needs real KVM + GPU host)

```sh
scripts/run-google.sh        # builds release, tees serial log to boot-*.log
```

Disk order matters (fstab.ranchu): system, vendor, userdata (vdc),
encryptionkey/metadata (PCI slot 6). Devices: net-user NAT
(10.0.2.15/24), gpu-3d capset, input, rng/console/vsock.

## 4. Acceptance checklist (evidence required at each step)

- [ ] Boot log: kernel ranchu banner on serial, virtio-pci devices
      probed (blk vda..vdd, net, gpu, input, rng, console, vsock),
      first-stage init mounts super logical partitions (AVB vbmeta),
      /metadata and /data mount, no fatal init failure.
- [ ] Android init completes: `sys.boot_completed=1` equivalent in
      log, launcher/surfaceflinger up, framebuffer scanout shows UI.
- [ ] Network: guest DHCP 10.0.2.15, DNS resolves, HTTPS works.
- [ ] Install Clash of Clans (Play Store or split APKs incl.
      arm64-v8a native split); native bridge loads arm64 libs.
- [ ] Login (Supercell ID / Google Play Games) succeeds.
- [ ] Enter game: village renders (GLES/Vulkan via gfxstream),
      touch input works, session stays connected.
- Record at each step: serial log file, screenshot/scanout dump,
  exact blocker text if a step fails (emulator detection, missing
  Play services, renderer, network). Do not claim playable before
  the last box has real evidence.

## Automated vs host-bound

Automated anywhere: image download/checksum/extract, userdata
creation, preflight checks, build, device-model tests (`cargo test`),
boot-preparation run (kernel/ramdisk/disks loaded+verified).
Host-bound: actual KVM boot, GPU rendering, Play services login,
gameplay. No step above fakes those.
