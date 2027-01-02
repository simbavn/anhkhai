# android-rust-emu — giả lập Android bằng Rust, hướng siêu nhẹ (MVP)

MVP đầu tiên của một VMM (virtual machine monitor) viết bằng Rust thuần,
mục tiêu cuối là chạy Android guest với overhead thấp nhất có thể.
**Bản MVP này chưa boot được Android** — phạm vi thật được ghi rõ bên dưới.

## Kiến trúc

```
┌────────────────────────────────────────────────────────────┐
│ android-rust-emu (Rust, 0 crate ngoài, binary ~320 KiB)    │
│  - cấu hình VM: RAM / vCPU / màn hình                      │
│  - cấp phát guest RAM bằng mmap (lazy, chưa chạm = 0 RAM)  │
│  - framebuffer RGBA8888                                    │
│  - nhận diện image: Android boot / sparse / ext4 / qcow2   │
│                     / bzImage / ELF                        │
│  - lõi KVM: tạo VM, map RAM, tạo vCPU, chạy payload,       │
│    xử lý IO/HLT exit (ioctl trực tiếp, không qua crate)    │
├────────────────────────────────────────────────────────────┤
│ Linux kernel host: KVM (hardware acceleration)             │
│  - CPU ảo hoá bằng VT-x/AMD-V, không dịch lệnh             │
├────────────────────────────────────────────────────────────┤
│ Guest (giai đoạn sau): kernel + Android image có sẵn       │
│  - dùng kernel bzImage/Image và system image dựng sẵn,     │
│    không tự viết lại Android                                │
└────────────────────────────────────────────────────────────┘
```

**Tự viết bằng Rust:** toàn bộ VMM ở trên (cấu hình, quản lý bộ nhớ khách,
framebuffer, probe image, giao tiếp KVM qua ioctl, xử lý VM exit).
**Dựa vào có sẵn:** KVM của Linux kernel host để tăng tốc CPU; kernel và
Android system image của guest sẽ dùng bản dựng sẵn (x86_64 hoặc arm64
tuỳ host), không viết lại.

Vì sao siêu nhẹ: 0 dependency, `opt-level=z` + LTO + strip, guest RAM là
mmap lazy nên RAM host chỉ tốn theo trang guest thật sự chạm tới,
framebuffer là một buffer phẳng duy nhất.

## Build & chạy

Cần Rust stable (rustup) trên Linux x86_64:

```sh
cargo build --release
cargo test

# Cấu hình mặc định: RAM 2048 MiB, 2 vCPU, màn hình 1080x2400
./target/release/android-rust-emu

# Tuỳ chỉnh + probe image/kernel
./target/release/android-rust-emu --ram-mib 4096 --cpus 4 \
    --width 720 --height 1280 \
    --image system.img --kernel bzImage

# Chỉ probe host/image, không chạy payload
./target/release/android-rust-emu --probe
```

| Tham số | Mặc định | Ý nghĩa |
|---|---|---|
| `--ram-mib` | 2048 | RAM máy ảo (128–65536 MiB) |
| `--cpus` | 2 | Số vCPU (1–32) |
| `--width` / `--height` | 1080 / 2400 | Màn hình, framebuffer RGBA8888 |
| `--image` | — | Android image để nhận diện định dạng |
| `--kernel` | — | Kernel image để nhận diện định dạng |
| `--probe` | tắt | Chỉ probe, không chạy payload |

Trên host có `/dev/kvm`, chương trình tạo VM thật, map guest RAM, tạo
vCPU và chạy payload real-mode tại reset vector `0xFFFF0` (in `OK` ra
debug port `0xE9` rồi `HLT`), xử lý các VM exit IO/HLT/shutdown.

Trên host **không** có `/dev/kvm`, payload được chạy bằng một trình
thông dịch tí hon 4 opcode (MOV/OUT/NOP/JMP/HLT) chỉ để kiểm chứng
đường ống nạp-và-chạy. Đây **không** phải giả lập x86 và không chạy
được Android.

## Kết quả kiểm thử thực tế (môi trường làm MVP này)

Môi trường: Linux x86_64 trong VM, **không có `/dev/kvm`**, không có
cờ ảo hoá VT-x/AMD-V, 4 CPU, ~7.8 GiB RAM. Rust 1.101.0 stable.

- `cargo test`: **4/4 passed** (cấu hình+validate, nhận diện 6 loại
  image, ghi RAM khách + chặn ghi vượt biên, thông dịch payload).
- `cargo build --release`: thành công, binary **326,528 byte (~319 KiB)**.
- Chạy mặc định (RAM 2048 MiB, 2 vCPU, 1080×2400): mmap 2 GiB guest RAM
  OK, framebuffer 9.9 MiB cấp phát+vẽ OK, nhận diện đúng file boot image
  và bzImage mẫu, payload cho ra `"OK\n"` + halt, RSS cuối ~2.1 MiB
  (guest RAM lazy nên chưa tốn RAM host).
- Chạy cấu hình nhỏ (512 MiB, 1 vCPU, 720×1280): OK, RSS ~2.2 MiB.
- Tham số sai (`--ram-mib 64`): báo lỗi rõ ràng, exit code 1.
- **Chưa kiểm chứng được:** đường chạy KVM thật (tạo VM/vCPU/VM exit) vì
  host này không có `/dev/kvm`; code đã viết theo `linux/kvm.h` nhưng
  cần chạy thử trên host có KVM mới khẳng định được.
- **Chưa boot Android:** chưa nạp kernel, chưa có thiết bị ảo.

## Còn thiếu để boot Android thật (theo thứ tự)

1. **Host có KVM** (bare metal hoặc VM bật nested virtualization) để
   kiểm chứng và phát triển tiếp đường KVM.
2. **Nạp kernel theo boot protocol** (bzImage x86_64: setup header,
   cmdline, initrd; hoặc arm64 Image + device tree nếu host arm64),
   dựng bảng MP/ACPI tối thiểu, đặt thanh ghi vCPU ban đầu.
3. **Thiết bị ảo tối thiểu:** serial console (16550), virtio-blk cho
   system/data image, virtio-net, ngắt IOAPIC/LAPIC qua KVM irqchip.
4. **Hiển thị:** virtio-gpu hoặc simple-framebuffer + cửa sổ host;
   nhập liệu virtio-input (cảm ứng/chuột/bàn phím).
5. **Android image phù hợp kiến trúc host:** x86_64 (vd Android-x86/
   BlissOS hoặc bản dựng AOSP x86_64) cho host x86_64; arm64 cho host
   arm64. Chạy Android arm64 trên host x86_64 sẽ cần dịch lệnh (rất
   nặng, đi ngược mục tiêu siêu nhẹ) nên không khuyến nghị.

## Quyết định cần sếp chốt để đi tiếp

- Kiến trúc đích: Android **x86_64** trên host x86_64 có KVM (khuyến
  nghị), hay arm64?
- Có host nào có `/dev/kvm` để kiểm chứng đường KVM thật không?
- Android image dùng bản nào (tự dựng AOSP hay bản có sẵn)?

---

## Cập nhật v0.2 — hướng x86_64 + image dựng sẵn, tiêu chí Clash of Clans

Sếp đã chốt: **x86_64, Android image dựng sẵn, không tự dựng AOSP**, và
tiêu chí chấp nhận cuối là chạy được **Clash of Clans** (bằng chứng thật,
không hứa trước).

### Chọn image: hai vai trò khác nhau

**1. Image bring-up (boot thử VMM): Android-x86 9.0-r2 x86_64**
- File: `android-x86_64-9.0-r2.iso`, 965.738.496 byte (921 MiB).
- Nguồn: trang tải chính thức của dự án Android-x86
  (https://www.android-x86.org/download.html) trỏ tới SourceForge
  `android-x86/Release 9.0/`.
- Giấy phép: dự án Android-x86 theo Apache License 2.0, một số thành
  phần (kernel) theo GPL 2.0+.
- Lý do chọn: chạy trên phần cứng PC chuẩn (kernel 4.19, Mesa), nhẹ,
  hợp để kiểm chứng đường boot bzImage + thiết bị ảo của VMM tự viết.
- Giới hạn với Clash of Clans: image chính thức **không có Google Play
  services/Play Store**, và lớp dịch ARM (native bridge) của
  Android-x86 dựa vào libhoudini độc quyền tải riêng, giấy phép không
  rõ ràng — không dùng làm đường hợp pháp để chạy game ARM64.

**2. Image đích cho Clash of Clans: Google emulator system image x86_64**
- Ví dụ hiện tại: `system-images;android-35;google_apis;x86_64` rev 9,
  `x86_64-35_r09.zip` 1.738.815.903 byte từ
  `https://dl.google.com/android/repository/sys-img/google_apis/`
  (bản `google_apis_playstore` tương ứng 1.762.061.559 byte, có Play
  Store nhưng khoá root).
- Image này có sẵn `libndk_translation.so` (dịch **arm64-v8a** sang
  x86_64, ABI list `x86_64,arm64-v8a`), Google Play services và đồ hoạ
  OpenGL ES/Vulkan qua gfxstream/virtio-gpu của Android Emulator.
- Giấy phép: Android SDK License; `libndk_translation` là binary độc
  quyền của Google, chỉ được dùng trong image của Google — **không**
  tách ra đóng gói lại vào image khác. Berberis mã nguồn mở trong AOSP
  chỉ dịch riscv64, không dịch ARM64.
- Hệ quả kiến trúc: để chơi Clash of Clans hợp pháp, VMM phải boot
  được chính image Google này (kernel ranchu, phân vùng super/userdata/
  metadata/vbmeta, thiết bị virtio/goldfish) thay vì ghép translator
  vào Android-x86. Đây là mốc khó hơn, làm sau khi đường boot cơ bản
  chạy trên host KVM thật.
- Clash of Clans hiện yêu cầu Android 7.0+, RAM tối thiểu 0,5–1 GiB,
  màn hình từ 800×480, mạng; bản phân phối qua Play là app bundle với
  native split **arm64-v8a/armeabi-v7a** (không có x86_64), nên bắt buộc
  có dịch ARM64. Game cũng có thể chặn môi trường giả lập/custom ROM;
  chỉ kết luận khi có bằng chứng chạy thật.

### Đã thêm ở v0.2

- `src/bzimage.rs`: parse setup header, lập boot plan, dựng zero page
  (boot_params + e820 + cmdline/initrd pointers), GDT.
- `src/serial.rs`: mô hình UART 16550A (COM1 0x3F8, IRQ 4).
- `src/virtio.rs`: split virtqueue, virtio-blk (đọc/ghi/flush/get-id)
  trên file backing, hàng đợi sự kiện input cảm ứng (evdev).
- Đường KVM boot: tạo irqchip + PIT, đặt TSS addr, nạp kernel/initrd/
  boot_params/cmdline/GDT vào guest RAM, đặt thanh ghi vào protected
  mode 32-bit (RIP=kernel, RSI=boot_params), vòng lặp xử lý IO exit cho
  serial/debug console và báo MMIO chưa mô hình hoá.
- `--boot --kernel <bzImage> --initrd <img> --cmdline <str> [--disk <img>]`:
  trên host có `/dev/kvm` sẽ boot thật và in serial console; không có
  KVM thì nạp + kiểm chứng mọi thứ trong guest RAM rồi dừng đúng điểm
  cần hypervisor, báo rõ Android chưa boot.

### Kiểm chứng trên máy thật có KVM

```sh
# user cần quyền /dev/kvm (thường: sudo usermod -aG kvm $USER, đăng nhập lại)
ls -l /dev/kvm
cargo build --release && cargo test
./target/release/android-rust-emu --ram-mib 4096 --cpus 2 \
  --width 1080 --height 2400 --boot \
  --kernel kernel --initrd initrd.img \
  --cmdline "console=ttyS0 earlyprintk=serial root=/dev/ram0 androidboot.hardware=android_x86_64"
# Kỳ vọng: log kernel qua serial; điểm dừng tiếp theo sẽ là thiết bị
# lưu trữ/hiển thị nếu kernel không thấy system image.
```

### Kết quả kiểm thử v0.2 (môi trường không có /dev/kvm)

- Tải thật `android-x86_64-9.0-r2.iso`: đúng 965.738.496 byte,
  SHA-1 `1cc85b5ed7c830ff71aecf8405c7281a9c995aa0`,
  SHA-256 `f7eb8fc56f29ad5432335dc054183acf086c539f3990f0b6e9ff58bd6df4604e`.
  Bóc ISO được: `kernel` 7.511.040 byte (bzImage 4.19.110-android-x86_64),
  `initrd.img` 1.358.743 byte, `ramdisk.img` 1.914.143 byte,
  `system.sfs` 942.682.112 byte (squashfs).
- Cấu hình kernel nhúng trong bzImage (IKCONFIG): `VIRTIO_PCI=y`,
  `VIRTIO_BLK=y`, `VIRTIO_NET=m`, `DRM_VIRTIO_GPU=m`, `VIRTIO_INPUT=m`,
  `SERIAL_8250_CONSOLE=y`, `SQUASHFS=y`, `ISO9660_FS=y`,
  `ANDROID_BINDER_IPC=y`, `BINFMT_MISC=m`. Tức đường virtio-pci +
  serial console là đúng hướng cho image này.
- `cargo test`: 11/11 passed (bzImage parse/plan/zero-page, serial
  16550, virtqueue + virtio-blk đọc/ghi thật trên file, input, cấu hình,
  nhận diện image, guest RAM).
- Chạy `--boot` với kernel/initrd thật của Android-x86 9.0-r2, RAM
  4096 MiB, 2 vCPU, 1080×2400: parse header boot protocol 2.13, nạp và
  kiểm chứng kernel @0x100000, boot_params @0x10000, cmdline @0x20000,
  initrd @0x7feb4000, GDT @0x500 trong guest RAM; RSS 19,0 MiB.
  Điểm dừng chính xác: tạo KVM VM/vCPU và vào kernel tại 0x100000 với
  RSI=0x10000 — cần `/dev/kvm`, môi trường này không có nên **Android
  chưa boot**, chưa có log init/Android.
- Binary release v0.2: ~340 KiB, 0 crate ngoài.

---

## Cập nhật v0.3 — transport virtio-pci

- `src/pci.rs`: PCI bus cơ chế config #1 (0xCF8/0xCFC), host bridge
  00:00.0 (8086:1237), virtio-blk legacy 00:01.0 (1af4:1001, subsystem
  1af4:0002, IRQ 11, BAR0 I/O 64 byte có sizing probe/assign, command
  I/O enable). Thanh ghi virtio legacy: host/guest features (quảng bá
  VIRTIO_BLK_F_FLUSH), queue select/size (128)/PFN, notify, status
  (reset khi ghi 0), ISR clear-on-read, capacity sectors tại 0x14.
- Vòng lặp KVM boot đã nối PCI: IO exit được phân dispatch cho serial,
  PCI config, BAR0 virtio; notify hoàn thành thì phát IRQ 11 qua
  KVM_IRQ_LINE. Đọc/ghi IO đúng kích thước 1/2/4 byte.
- Test mô phỏng chuỗi driver kernel (12/12 test passed): dò PCI, BAR
  sizing `0xffffffc1`, gán 0xC000, đàm phán feature, đặt queue, ghi
  rồi đọc lại dữ liệu trên file đĩa thật, kiểm tra ISR/used ring/status.
- Chạy thật với ISO Android-x86 làm `--disk`: capacity 1.886.208
  sector, selftest đọc sector 64 qua virtio-pci/virtio-blk và kiểm
  chứng chữ ký ISO9660 `CD001`, IRQ/ISR/used_idx đúng, RSS 19,1 MiB,
  binary release 353.832 byte. Đây là bằng chứng mô hình thiết bị,
  **chưa** phải kernel khách đã chạy (môi trường không có /dev/kvm).

### Kiểm chứng trên host KVM thật (mục tiêu: kernel thấy ISO qua virtio-blk)

```sh
cargo build --release && cargo test
./target/release/android-rust-emu --ram-mib 4096 --cpus 2 \
  --width 1080 --height 2400 --boot \
  --kernel kernel --initrd initrd.img \
  --disk android-x86_64-9.0-r2.iso \
  --cmdline "console=ttyS0 earlyprintk=serial root=/dev/ram0 DEBUG=2 SRC= DATA="
# Kỳ vọng trong log serial: virtio-pci nhận diện 1af4:1001, dòng
# "virtio_blk virtio0: [vda] 1886208 512-byte logical blocks",
# initrd tìm thấy system.sfs trên /dev/vda và chuyển sang Android init.
# Nếu kernel dừng trước đó, log serial + dòng [mmio] sẽ chỉ đúng điểm kẹt
# (thường là ACPI/IRQ routing hoặc thiết bị hiển thị).
```

---

## Cập nhật v0.4 — ACPI/MP table + PCI IRQ routing

- `src/acpi.rs` sinh bảng trong Rust, nạp vào guest RAM vùng reserved
  0xE0000–0xF0000 khi `--boot`: RSDP (rev 2, checksum 20 byte + mở
  rộng), XSDT → FADT + MADT, FADT (DSDT pointer 32/64-bit, SCI IRQ 9,
  PM timer), MADT (LAPIC 0xFEE00000, IOAPIC 0xFEC00000, override
  IRQ0→GSI2, NMI LINT1, entry LAPIC theo số vCPU), DSDT AML tối thiểu
  khai báo `\_SB_.PCI0` `_HID="PNP0A03"` với `_PRT` route PCI slot 1
  INTA → GSI 11 (khớp interrupt line trong PCI config và IRQ phát qua
  KVM_IRQ_LINE).
- MP table dự phòng: floating pointer `_MP_` @0xF0000, config `PCMP`
  @0xE8000 gồm processor/bus PCI+ISA/IOAPIC/interrupt assignment
  (slot 1 INTA → pin 11, timer IRQ0 → pin 2, ExtINT/NMI local).
- Test 17/17 passed: chữ ký, độ dài, checksum mọi bảng = 0, XSDT/FADT
  con trỏ đúng, duyệt entry MADT, DSDT chứa PNP0A03/_PRT/GSI 11, MP
  routing đúng. Chạy thật nạp+kiểm chứng 7 bảng trong guest RAM,
  RSS 19,2 MiB, binary ~355 KiB.
- Chưa khẳng định được khi không có KVM: kernel có chấp nhận DSDT/MP
  table hay không, IRQ 11 có tới driver virtio-pci hay không, và điểm
  kẹt tiếp theo (hiển thị/input) — chỉ log serial trên host KVM thật
  mới kết luận được.

Kỳ vọng log serial bổ sung trên KVM thật:

```
ACPI: RSDP 0x00000000000E0000 ... (v02 RUSTVM)
ACPI: XSDT/FACP/APIC/DSDT ... RUSTVM
smpboot: Allowing 2 CPUs
IOAPIC[0]: apic_id 0, version 17, address 0xfec00000, GSI 0-23
pci 0000:00:01.0: [1af4:1001] ... IRQ 11
virtio-pci 0000:00:01.0: enabling device
virtio_blk virtio0: [vda] 1886208 512-byte logical blocks
```

---

## Cập nhật v0.5 — virtio-net (không chờ host KVM)

Sếp chốt không có host /dev/kvm, cứ làm tiếp phần chuẩn bị được.

- virtio-net legacy PCI slot 2 (1af4:1000, subsystem 1af4:0001, IRQ 10,
  bật bằng `--net`): BAR0 I/O, feature MAC|STATUS, config MAC
  52:54:00:12:34:56 + link-up, hàng đợi RX (0) / TX (1) queue size 128,
  header virtio-net 10 byte, ISR/IRQ đúng chuẩn legacy.
- Backend hiện là **loopback**: gói TX được trả vào buffer RX khách đã
  post; chưa có TAP/user-net nên chưa ra internet được — điểm nối
  backend nằm ở `process_tx`/`inject_rx` trong `src/virtio.rs`.
  Clash of Clans cần mạng thật, phần này là chuẩn bị transport.
- ACPI `_PRT` và MP table thêm route slot 2 INTA → GSI/pin 10.
- Vòng lặp KVM IO exit phát đúng IRQ theo thiết bị (blk 11, net 10).
- Test 18/18 passed, gồm chuỗi driver virtio-net: dò PCI, BAR sizing,
  feature/MAC/link, đặt RX/TX queue, post RX buffer, gửi frame TX,
  loopback nhận lại đúng payload, ISR/used ring/IRQ 10 đúng.

---

## Cập nhật v0.6 — virtio-gpu scanout + virtio-input

- Transport virtio-pci **hiện đại** (capability common/notify/ISR/device
  config qua MMIO BAR 64 KiB, đàm phán VIRTIO_F_VERSION_1, queue setup
  qua common config, notify theo multiplier, ISR clear-on-read), nối
  vào KVM MMIO exit + IRQ.
- virtio-gpu 2D slot 3 (1af4:1050, IRQ 12, `--gpu`): GET_DISPLAY_INFO
  theo độ phân giải cấu hình, RESOURCE_CREATE_2D/UNREF,
  ATTACH/DETACH_BACKING, SET_SCANOUT, TRANSFER_TO_HOST_2D vào
  framebuffer host, RESOURCE_FLUSH.
- virtio-input slot 4 (1af4:1052, IRQ 5, `--input`): config
  ID_NAME/ID_SERIAL/ID_DEVIDS/PROP_BITS/EV_BITS (ABS_MT_POSITION_X/Y,
  BTN_TOUCH), event queue giao sự kiện chạm/chuột/phím, status queue.
- ACPI `_PRT`/MP routing: slot1→GSI11 (blk), slot2→10 (net),
  slot3→12 (gpu), slot4→5 (input), không trùng IRQ.
- Test 20/20 passed: chuỗi driver GPU (capability walk, BAR sizing,
  feature, queue, display info 1080×2400, tạo resource, attach backing,
  scanout, transfer kiểm chứng pixel, flush) và input (config name/
  EV_BITS, post event buffer, inject touch down, đọc đúng sự kiện).
- **Giới hạn đồ họa, nói rõ:** đây là scanout 2D vào framebuffer host,
  chưa có cửa sổ hiển thị, chưa tăng tốc OpenGL ES/Vulkan. Image Google
  đích dùng gfxstream/virtio-gpu 3D cho Clash of Clans; phần đó là mốc
  riêng, khó hơn nhiều, chưa làm. Tương tự input chưa nối chuột/bàn
  phím host thật.

---

## Đổi hướng: chỉ đường Google image chơi được Clash of Clans

Sếp chốt bỏ Android-x86/libhoudini. Mọi mốc tiếp theo phục vụ trực tiếp
Google emulator system image x86_64. Code tái dùng: bzImage loader,
PCI/virtio transport (blk/net/gpu/input), ACPI/MP, serial. Phần riêng
Android-x86 (ISO/system.sfs/initrd) dừng, không phát triển thêm.

### Mốc 1 — image đích thật, đã kiểm chứng

- `system-images;android-35;google_apis;x86_64` rev 9,
  `x86_64-35_r09.zip` 1.738.815.903 byte từ dl.google.com, SHA-1
  `0103e6dab21290c4b9d16550a3ce99476f884eef` khớp repository XML chính thức.
- Nội dung: `kernel-ranchu` 20.374.528 byte (bzImage 6.6.50-android15),
  `ramdisk.img` 2.154.591 byte (LZ4), `system.img` 3.576.692.736 byte
  là đĩa GPT chứa `vbmeta` (1 MiB) + `super` (3.408 MiB),
  `vendor.img` 116.391.936 byte, `encryptionkey.img` 18.874.368 byte.
- `build.prop` chứng minh đường chơi CoC:
  `ro.system.product.cpu.abilist=x86_64,arm64-v8a`,
  `ro.dalvik.vm.native.bridge=libndk_translation.so`,
  `ro.enable.native.bridge.exec=1`, SDK 35,
  fingerprint `google/sdk_gphone64_x86_64/emu64xa:15/...`.
- Nạp thử không KVM: kernel-ranchu boot protocol 2.15 + ramdisk +
  cmdline `8250.nr_uarts=1 clocksource=pit console=ttyS0
  androidboot.hardware=ranchu` nạp và kiểm chứng trong guest RAM
  4 GiB/4 vCPU, RSS 45,3 MiB. Điểm dừng: tạo KVM VM/vCPU — không có
  /dev/kvm nên Android chưa boot.

### Mốc tiếp theo

1. Multi-disk virtio-blk: system.img (GPT super/vbmeta), vendor.img,
   userdata/encryptionkey; cmdline androidboot đầy đủ cho ranchu.
2. User-net backend thật (DHCP/DNS/NAT) thay loopback.
3. Virtio-gpu capset gfxstream cho OpenGL ES/Vulkan; goldfish/ranchu
   device theo log thật khi có KVM.
4. Chấp nhận: boot log/màn hình → cài Clash of Clans → đăng nhập →
   vào game, bằng chứng thật từng bước.

### Mốc 2 — multi-disk virtio-blk cho image Google (v0.7)

- `--disk` lặp lại được: đĩa 1 slot 1/IRQ 11 (system), đĩa tiếp theo
  slot 5/IRQ 6, slot 6/IRQ 7, slot 7/IRQ 8, slot 8/IRQ 14. ACPI
  `_PRT`/MP routing cập nhật đủ 8 slot, không trùng IRQ.
- Gắn thật 4 đĩa image Google: system.img 6.985.728 sector (GPT
  super/vbmeta), vendor.img 227.328 sector, userdata.img 8 GiB sparse
  tự tạo 16.777.216 sector, encryptionkey.img 36.864 sector; cả ba
  image Google đều là đĩa GPT. Selftest driver đọc sector 1 của
  system.img qua virtio-blk kiểm chứng chữ ký GPT `EFI PART`.
- Chạy chuẩn bị boot đầy đủ: kernel-ranchu + ramdisk + 4 đĩa +
  net/gpu/input, RAM 4 GiB/4 vCPU, RSS 45,2 MiB, binary 390.224 byte,
  test 20/20. Điểm dừng vẫn là /dev/kvm: Android chưa boot.

### Mốc 3 — user-net backend thật (v0.8)

- `--net-user`: backend NAT trong Rust, không cần TAP/root. Guest
  10.0.2.15/24, gateway 10.0.2.2, DNS 10.0.2.3 (quy ước emulator).
- Đã làm: ARP reply, DHCP OFFER/ACK (IP/mask/router/DNS/lease),
  ICMP echo, NAT UDP qua socket host thật, DNS 10.0.2.3:53 chuyển tới
  resolver thật, TCP proxy tối thiểu (SYN → TcpStream host, dữ liệu
  hai chiều, FIN/RST, checksum TCP/IP đúng).
- Test 22/22 passed: guest xin ARP/DHCP/ping, UDP NAT tới echo server
  cục bộ nhận đúng payload, TCP SYN→SYN-ACK→gửi dữ liệu→nhận "hello"
  từ server cục bộ qua proxy.
- Giới hạn: chưa có NAT inbound/port-forward, chưa xử lý phân mảnh,
  TCP chưa có retransmit/window đầy đủ, chưa IPv6. Đủ đường ra ngoài
  cho game theo mô hình; khẳng định thật cần guest chạy trên KVM.

### Mốc 4 — virtio-gpu capset gfxstream, phần plumbing (v0.9)

- `--gpu-3d`: quảng bá VIRTIO_GPU_F_VIRGL, num_capsets=1,
  GET_CAPSET_INFO trả capset gfxstream-vulkan (id 3), GET_CAPSET trả
  blob tối thiểu (wire format + Vulkan 1.3), CTX_CREATE/DESTROY,
  CTX_ATTACH/DETACH_RESOURCE, RESOURCE_CREATE_3D,
  TRANSFER_TO/FROM_HOST_3D, SUBMIT_3D được parse + fence response.
- Test 23/23 passed gồm chuỗi driver capset đầy đủ.
- **Giới hạn renderer, nói thẳng:** máy hiện tại chỉ có Vulkan loader
  (`libvulkan.so.1`), không có ICD/driver GPU, không EGL/GLES, không
  /dev/dri. SUBMIT_3D chưa được thực thi trên GPU thật; capset blob
  chưa có physical-device features/limits thật. Đây là plumbing giao
  thức để nối renderer gfxstream/virglrenderer khi có host đồ họa,
  chưa phải tăng tốc OpenGL ES/Vulkan và chưa đủ để CoC render.
  Vì vậy capset chỉ bật khi có `--gpu-3d`, mặc định tắt.

### Bổ sung blob + giao diện renderer (v0.10)

- RESOURCE_CREATE_BLOB / SET_SCANOUT_BLOB / RESOURCE_MAP_BLOB
  (OK_MAP_INFO) / RESOURCE_UNMAP_BLOB, trait `GpuRenderer` là điểm nối
  host renderer thật; hiện gắn `StubRenderer` ghi nhận submission/blob.
- Lựa chọn thư viện renderer: gfxstream (Google, Apache-2.0, thư viện
  build vào emulator/VMM, không có bản phát hành độc lập; đúng đường
  GLES/Vulkan của image Google), virglrenderer (MIT, thư viện host
  virtio-gpu 3D, guest Mesa virgl/Venus), rutabaga_gfx của crosvm
  (BSD, Rust, bọc gfxstream/virglrenderer). Trên máy này không có gói
  nào trong ba lựa chọn, không EGL/GLES/ICD, chỉ Vulkan loader.
  Dung lượng thực tế phụ thuộc bản build host; cả ba đều phá vỡ mục
  tiêu binary vài trăm KiB nếu đóng gói kèm, nên để dạng thư viện
  host tùy chọn khi có máy đồ họa.
- Test 23/23 passed, gồm vòng đời blob 1 MiB + scanout blob + map.

### Rà soát yêu cầu ranchu + thiết bị còn thiếu (v0.11)

Bằng chứng từ image thật:
- Ramdisk gồm 2 archive LZ4: archive 2 chứa `first_stage_ramdisk/
  fstab.ranchu` và modules first-stage: `virtio_blk`, `virtio_console`,
  `virtio_dma_buf`, `virtio_pci` (+legacy/modern), `virtio-rng`,
  `vmw_vsock_virtio_transport`. Không có goldfish module nào.
- `fstab.ranchu`: system/vendor/product/system_ext logical (super)
  AVB vbmeta first-stage; `/data` là `/dev/block/vdc` ext4 mã hoá
  fileencryption, keydirectory /metadata; `/metadata` là
  `/dev/block/pci/pci0000:00/0000:00:06.0/by-name/metadata`;
  sdcard voldmanaged trên vdf; zram swap.
- GPT thật: system.img = vbmeta+super, vendor.img = vendor,
  encryptionkey.img = metadata.

Hệ quả bố trí PCI đã sửa cho khớp fstab: đĩa slot 1/2/3/6
(system/vendor/userdata/encryptionkey) để userdata là vdc và metadata
đúng slot 6; net slot 7, gpu slot 8, input slot 9, rng slot 10,
console slot 11, vsock slot 12. ACPI _PRT/MP routing cập nhật theo.

Thiết bị bổ sung `--ranchu-devices`: virtio-rng legacy (đổ
/dev/urandom), virtio-console legacy (RX/TX, cols/rows),
virtio-vsock hiện đại (guest CID 3, parse gói TX).
- Bắt buộc cho boot: virtio-blk đa đĩa đúng slot, virtio-pci,
  serial/console, rng (entropy cho init/crypto), gpu/input/net.
- Cần khi có log KVM thật mới khẳng định: vsock host services,
  goldfish_pipe/address_space/sync (không thấy module/bằng chứng
  trong ramdisk; ranchu hiện đại dùng virtio), virtio_dma_buf.

### Runbook chạy thật (v0.12)

`RUNBOOK.md` + `scripts/preflight.sh` + `scripts/run-google.sh`:
preflight kiểm tra /dev/kvm, vmx/svm, /dev/dri, Vulkan ICD, EGL/GLES,
image + SHA-1 chính thức, disk/RAM; script chạy đầy đủ 4 đĩa đúng
thứ tự fstab, net-user/gpu-3d/input/ranchu-devices, thu log serial;
checklist chấp nhận boot log → launcher → mạng → cài CoC → đăng nhập
→ vào game, mỗi bước cần bằng chứng thật. Chạy preflight trên máy
hiện tại: FAIL đúng các mục host (kvm/cpu flags/dri/ICD/EGL/GLES/RAM),
OK image/checksum/disk — điểm dừng được tự động hoá kiểm chứng.

### Đường miễn phí: GitHub Actions (v0.13)

Chốt của sếp: tất cả không mất tiền, không host/dịch vụ trả phí,
không tự tạo tài khoản/trả phí. Đường miễn phí thật:
- Repo GitHub **công khai**: Actions runner Ubuntu x64 tiêu chuẩn
  miễn phí, có /dev/kvm sau bước udev `99-kvm4all` (runner x64 Linux
  hỗ trợ tăng tốc phần cứng cho Android SDK tools; nested virt không
  được GitHub cam kết chính thức nên phải kiểm chứng bằng log thật).
- Đồ họa phần mềm miễn phí: Mesa lavapipe (Vulkan CPU) +
  llvmpipe EGL/GLES thay GPU thật; SwiftShader là lựa chọn tương
  đương phía Android emulator. Renderer gfxstream thật vẫn cần nối
  vào trait GpuRenderer; workflow cài sẵn ICD/EGL/GLES để preflight
  qua được phần đồ họa phần mềm.
- `.github/workflows/boot-google.yml`: bật KVM, cài đồ họa phần mềm,
  cargo test/build, tải image Google + kiểm SHA-1 chính thức, tạo
  userdata, preflight, boot tối đa 10 phút thu log serial, upload
  artifact log. Giới hạn job 60 phút, timeout boot 600s.
- Cần sếp cấp: một repo GitHub công khai (hoặc quyền push vào repo
  có sẵn) để chạy workflow; Everest không tự tạo tài khoản.
- Clash of Clans trên CI: chỉ kiểm chứng tới mức miễn phí cho phép
  (boot log, launcher/scanout, mạng); đăng nhập tài khoản game trên
  runner công khai không nên làm (bảo mật + điều khoản), bước đó cần
  máy của sếp/người dùng.

### Sửa boot KVM theo log Actions thật (v0.14)

Log thật `logs/boot-20261231-053120.log` trên repo simbavn/anhkhai:
KVM API 12 có, kernel/ramdisk/4 đĩa nạp xong, treo không serial.
Sửa: nạp kernel tại pref_address (ranchu 0x1000000), e820 chừa lỗ
MMIO 0xE0000000..4GiB, đặt CPUID host-supported cho vCPU, zero regs,
flush serial ngay, heartbeat 10s đếm exit + log 20 IO đầu tiên,
cmdline earlyprintk=serial,0x3f8,115200 loglevel=8 nokaslr.

### Sửa IOAPIC bị RAM che (v0.15)

Log Actions v0.14: kernel + Android init chạy ~42s, dừng vì
`IOAPIC version 0, GSI 0-0`, PCI INT A không IRQ, virtio-pci probe
-5, init không thấy metadata/super/vbmeta. Nguyên nhân: vùng RAM
KVM 0..4GiB che MMIO IOAPIC/LAPIC. Sửa: tách RAM 0..0xE0000000 và
4GiB.. , lỗ MMIO không map để irqchip trong kernel trả lời.

### ACPI/BAR/INTx theo kiểm tra chéo (v0.16)

FADT HW-reduced ACPI (bit 20, bỏ SMI_CMD/ACPI_ENABLE, SCI GSI 9;
vsock chuyển IRQ 14), DSDT _BBN/_SEG/_CRS (bus 0, IO 0x1000-0xFFFF,
MMIO 0xE0000000-0xEFFFFFFF tránh IOAPIC/LAPIC/TSS), preset legacy
I/O BAR 0xC000+slot*0x40|1, modern BAR 0xE1000000/0xE1010000/
0xE1020000, bỏ MP entry trùng slot2, cờ PCI INTx active-low/level
0x000F, giữ level INTx theo ISR, script chạy tạm --cpus 1.

### Sửa _CRS WordBusNumber (v0.17)

Log Actions v0.16: ACPI/IOAPIC/IRQ routing qua, nhưng
`failed to parse _CRS error -5`, bus PCI không present, virtio
không probe. Nguyên nhân: WordBusNumber thiếu byte type-specific
flags. Sửa descriptor và khai bus range 0..255.

### _PRT Method + _STA/_CID (v0.18)

Log v0.17: _CRS/PCI enumerate qua, nhưng PCI INT A no GSI mọi slot,
virtio_blk probe -22, modern capability bad len 0, partition chưa
thấy. Sửa: _PRT dạng Method trả Package, thêm _CID PNP0A08 và
_STA 0x0F, bus range 0..0, DWordMemory writable.

### Capability chain byte-array (v0.19)

Config space modern (gpu/input/vsock) dựng dạng byte-array 128
byte: vendor/device, command/status caps, BAR, subsystem, cap
pointer 0x40, IRQ/pin, 4 vendor capability common/notify/isr/
device với len 16/20/16/16. Mọi đọc byte/word/dword cắt cùng
mảng byte.

### Sửa AML PkgLength (v0.20)

Log v0.19 hết bad capability len nhưng _PRT vẫn no GSI. Nguyên
nhân: PkgLength gói >=64 byte mã hoá sai nibble. Sửa đúng chuẩn
ACPI: 4 bit thấp ở byte đầu, mỗi byte tiếp theo mang 8 bit kế.

### Legacy config byte-array (v0.21)

Log v0.20 hết no GSI, vda-vdd probe qua nhưng capacity 0.
Kernel đọc config theo từng byte; io_read legacy blk/net/console
dựng byte-array và cắt theo offset/size, capacity/MAC/cols/rows
đúng mọi byte.

### Common config offset chuẩn virtio (v0.22)

Log v0.21 capacity/partition đúng, vsock thiếu VERSION_1.
Offset common config sửa đúng chuẩn: device_feature_select
0x00, device_feature 0x04, driver_feature_select 0x08,
driver_feature 0x0C.

### Chẩn đoán init fatal reboot (v0.23)

Log v0.22 reboot bootloader lặng sau load module, không dòng
lỗi init. Thêm androidboot.init_fatal_panic=true và log số
request virtio-blk theo slot.

### Log blk chi tiết (v0.24)

Bảng slot-đĩa: slot1 system (vda, vbmeta+super), slot2 vendor
(vdb), slot3 userdata (vdc), slot6 encryptionkey/metadata
(vdd). Mỗi request log [blk-req] type/sector/len/status.
VM shutdown exit log rõ reason.

### boot_devices (v0.25)

Log v0.24 chỉ GPT scan rồi reboot lặng. Thêm
androidboot.boot_devices=pci0000:00/0000:00:06.0 (slot
metadata) để init tìm boot device/by-name.

### Rà chéo v0.25 (v0.26)

boot_devices đủ slot 01/02/03/06; guest reset 0xCF9 bit2 /
0x64=0xFE log + break, IO port lạ log một lần; workflow in
tail log, exit code thật, commit log vào logs/.

### Log blk slot (v0.27)

[blk-req] kèm slot, bảng slot-đĩa in đầu log, .gitignore
ngoại lệ logs/, workflow git add -f logs/.

### Reset CMOS + logical partitions (v0.28)

Run #20: /metadata mount, super/vbmeta đọc thật, reboot lặng
4.286s trước logical partitions, reset port 0x71. Model CMOS
index 0x70=0x0F + OUT 0x71 = guest reset. Thêm
androidboot.verifiedbootstate=green.

### veritymode disabled (v0.29)

Run #21 reset CMOS thoát đúng, logical partitions vẫn kẹt.
Thêm androidboot.veritymode=disabled.

### slot suffix (v0.30)

Super geometry magic gDla đúng sector 4104. Thêm
androidboot.slot_suffix=_a, force_normal_boot=1.
