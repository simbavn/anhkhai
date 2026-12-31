#!/bin/sh
# Preflight for running the Google emulator image with android-rust-emu.
# Exit 0 only when the host can actually boot the guest.
set -u
fail=0
check() { # name, ok(0/1), hint
  if [ "$2" -eq 0 ]; then echo "OK   $1"; else echo "FAIL $1 -- $3"; fail=1; fi
}
[ -e /dev/kvm ] && [ -w /dev/kvm ]; check "/dev/kvm writable" $? "enable VT-x/AMD-V, load kvm module, add user to kvm group"
grep -Eq 'vmx|svm' /proc/cpuinfo; check "CPU virt flags (vmx/svm)" $? "host CPU/firmware must expose hardware virtualization"
[ -d /dev/dri ] && ls /dev/dri/renderD* >/dev/null 2>&1; check "/dev/dri render node" $? "GPU driver required for gfxstream renderer"
ls /usr/share/vulkan/icd.d/*.json >/dev/null 2>&1; check "Vulkan ICD" $? "install mesa-vulkan-drivers or vendor Vulkan driver"
ldconfig -p 2>/dev/null | grep -q 'libEGL\.so'; check "libEGL" $? "install libegl1 / Mesa EGL"
ldconfig -p 2>/dev/null | grep -q 'libGLESv2\.so'; check "libGLESv2" $? "install libgles2 / Mesa GLES"
IMG_DIR="${IMG_DIR:-images/google-35/x86_64}"
for f in kernel-ranchu ramdisk.img system.img vendor.img encryptionkey.img; do
  [ -s "$IMG_DIR/$f" ]; check "image $f" $? "download system-images;android-35;google_apis;x86_64 rev9 from dl.google.com and unzip"
done
ZIP="${ZIP:-images/x86_64-35_r09.zip}"
if [ -s "$ZIP" ]; then
  echo "0103e6dab21290c4b9d16550a3ce99476f884eef  $ZIP" | sha1sum -c - >/dev/null 2>&1
  check "image zip SHA-1 (official repository checksum)" $? "re-download x86_64-35_r09.zip"
else
  echo "SKIP image zip SHA-1 (zip not present, extracted images checked above)"
fi
free_gb=$(df -Pk . | awk 'NR==2 {print int($4/1048576)}')
[ "$free_gb" -ge 16 ]; check "free disk >= 16 GiB (have ${free_gb} GiB)" $? "userdata + images need space"
ram_gb=$(awk '/MemTotal/ {print int($2/1048576)}' /proc/meminfo)
[ "$ram_gb" -ge 8 ]; check "host RAM >= 8 GiB (have ${ram_gb} GiB)" $? "guest alone is configured 4 GiB"
if [ "$fail" -eq 0 ]; then echo "PREFLIGHT PASS: host can boot the guest"; else echo "PREFLIGHT FAIL: fix FAIL lines above; guest cannot boot here yet"; fi
exit $fail
