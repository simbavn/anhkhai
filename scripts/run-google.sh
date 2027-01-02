#!/bin/sh
echo "[slot-disk] slot1=system(vda vbmeta+super) slot2=vendor(vdb) slot3=userdata(vdc) slot6=encryptionkey/metadata(vdd)"
# Boot the Google android-35 google_apis x86_64 image (Clash of Clans path).
set -eu
cd "$(dirname "$0")/.."
IMG_DIR="${IMG_DIR:-images/google-35/x86_64}"
USERDATA="${USERDATA:-images/google-35/userdata.img}"
LOG="${LOG:-boot-$(date +%Y%m%d-%H%M%S).log}"
[ -s "$USERDATA" ] || truncate -s 8G "$USERDATA"
cargo build --release
echo "serial log: $LOG"
./target/release/android-rust-emu \
  --ram-mib 4096 --cpus 1 --width 1080 --height 2400 \
  --boot --net-user --gpu-3d --input --ranchu-devices \
  --kernel "$IMG_DIR/kernel-ranchu" \
  --initrd "$IMG_DIR/ramdisk.img" \
  --disk "$IMG_DIR/system.img" \
  --disk "$IMG_DIR/vendor.img" \
  --disk "$USERDATA" \
  --disk "$IMG_DIR/encryptionkey.img" \
  --cmdline "8250.nr_uarts=1 clocksource=pit console=ttyS0,115200 earlyprintk=serial,0x3f8,115200 loglevel=8 nokaslr androidboot.hardware=ranchu androidboot.selinux=permissive androidboot.qemu=1 androidboot.init_fatal_panic=true androidboot.verifiedbootstate=green androidboot.veritymode=disabled androidboot.slot_suffix=_a androidboot.force_normal_boot=1 androidboot.boot_devices=pci0000:00/0000:00:01.0,pci0000:00/0000:00:02.0,pci0000:00/0000:00:03.0,pci0000:00/0000:00:06.0" \
  2>&1 | tee "$LOG"
