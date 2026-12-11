# Floss: the Linux build of the Android Bluetooth stack.
# Mirrors build.py: stage a platform2-like tree, `gn gen`, `ninja bt:tools`,
# `ninja bt:all`, then `cargo build --release` for the Rust daemons.
{ lib, clangStdenv, sources, commonMk, rustPlatform, cargo, rustc, llvmPackages
, gn, ninja, python3, pkg-config, protobuf, flatbuffers, cxx-rs, bison, flex, gperf
, libchrome, modp_b64, sysprop, aconfig, pdl-compiler, grpcio-compiler
, abseil-cpp, dbus, double-conversion, fmt, glib, gtest, libevent, liblc3
, openssl, re2, tinyxml-2, libunwind, zlib, coreutils, nss, ffmpeg-headless }:

let
  basever = libchrome.version;
in
clangStdenv.mkDerivation {
  pname = "floss";
  version = "17.0.0_r2";

  src = sources.bluetooth;

  cargoDeps = rustPlatform.importCargoLock { lockFile = ./floss-Cargo.lock; };

  nativeBuildInputs = [
    gn ninja (python3.withPackages (p: [ p.six ])) pkg-config protobuf flatbuffers
    cxx-rs bison flex gperf llvmPackages.bintools
    rustPlatform.cargoSetupHook rustPlatform.bindgenHook cargo rustc
    sysprop aconfig pdl-compiler grpcio-compiler
  ];

  buildInputs = [
    libchrome modp_b64
    abseil-cpp dbus double-conversion fmt glib gtest libevent liblc3 openssl
    protobuf re2 tinyxml-2 libunwind zlib flatbuffers nss
    # AAC: the MMC daemon encodes with FFmpeg's native encoder.
    ffmpeg-headless
  ];

  # Upstream ships no Cargo.lock (ChromeOS uses a vendored crate repo); ours
  # was made with `cargo generate-lockfile`. It must be in place before
  # cargoSetupHook runs, which is also a postUnpack hook.
  postUnpack = ''
    cp ${./floss-Cargo.lock} $sourceRoot/Cargo.lock
  '';

  # Lets btmanagerd use virtual controllers (hci_vhci), for the VM tests.
  patches = [
    ../patches/floss-virtual-hci-devpath.patch
    # SCO over USB on mainline kernels: switch the btusb alt setting with HCI
    # Drv commands instead of ChromeOS-only MGMT opcodes.
    ../patches/floss-sco-hci-drv.patch
    # AAC (bt_nonstandard_codecs): Linux stubs for the vendor codecs Floss
    # references but only implements on Android (LHDC V5, getTrackBitRate).
    ../patches/floss-aac-build.patch
    # A2DP sink (music from a phone) on Linux: lifts the __ANDROID__ gates
    # in btif_av and writes the decoded PCM to a Unix socket that
    # floss-desktop-user reads.
    ../patches/floss-a2dp-sink.patch
    # Hands-free role (calls through a phone): starts Floss' HF client
    # beside the audio gateway, carries its SCO over HCI, and serves it on a
    # Unix socket that floss-desktop-user uses (system/btif/src/floss_hf_client.cc).
    ../patches/floss-hf-client.patch
    # The A2DP sink's AVRCP controller (track info, play/pause from the
    # desktop), served on a Unix socket like the HF client (needs its
    # floss_line_server).
    ../patches/floss-avrcp-ctrl.patch
    # Internet over a phone: enables PANU (no Java layer calls init() on
    # Linux) and serves it on a Unix socket for floss-desktop-system's
    # Network1 (sysprop bluetooth.profile.pan.panu.enabled, default on).
    ../patches/floss-pan.patch
    # Source and sink side by side: a device neither side knows yet (a
    # headset opening AVRCP first) goes by its SDP UUIDs, not by which side
    # has peers; one A2DP link per side instead of one in total; and no null
    # dereference on AVRCP_OPEN when a side is full.
    ../patches/floss-a2dp-coexist.patch
    # A codec chosen through SetAudioConfig (Highest) is selected even if
    # its priority was Highest already: SBC starts there, so without this
    # it could never be chosen again after AAC (headset profiles).
    ../patches/floss-a2dp-codec-choice.patch
    # Codecs (AAC with FFmpeg, LC3 for HFP) in a child process of
    # btadapterd (mmc_worker) instead of the MMC daemon over D-Bus: no
    # service of its own, and a codec that hangs is killed after 100 ms
    # (logged with a count) instead of holding up btadapterd.
    ../patches/floss-mmc-worker.patch
  ];

  postPatch = ''
    cxxVersion=${cxx-rs.version}
    source ${./floss-fixups.sh}
  '';

  configurePhase = ''
    runHook preConfigure

    staging=$NIX_BUILD_TOP/staging
    output=$NIX_BUILD_TOP/output
    mkdir -p $staging/external $output
    cp -r ${sources.platform2}/common-mk ${sources.platform2}/system_api ${sources.platform2}/.gn $staging/
    cp -r ${sources.proto_logging} $staging/external/proto_logging
    chmod -R u+w $staging
    patchShebangs $staging/common-mk
    # .gn runs every GN action via script_executable = "/usr/bin/env", which
    # does not exist in the build sandbox (patchShebangs cannot reach it).
    substituteInPlace $staging/.gn --replace-fail '"/usr/bin/env"' "\"$(command -v env)\""
    ln -s $PWD $staging/bt

    gn gen --root=$staging $output/out/Default --args='
      platform_subdir="bt"
      cc="clang" cxx="clang++" ar="llvm-ar"
      pkg_config="pkg-config"
      clang_cc=true clang_cxx=true
      OS="linux"
      sysroot="/"
      libdir="/usr/lib"
      build_root="'"$output"'"
      platform2_root="'"$staging"'"
      libbase_ver="${basever}"
      enable_exceptions=false
      external_cflags=[]
      external_cxxflags=["-DNDEBUG", "-Wno-vla-cxx-extension", "-Wno-unknown-warning-option"]
      enable_werror=false
      use={${commonMk.use { android = false; bt_nonstandard_codecs = true; clang = true; }}}
    '
    runHook postConfigure
  '';

  buildPhase = ''
    runHook preBuild
    ninja -j$NIX_BUILD_CORES -C $output/out/Default bt:tools
    ninja -j$NIX_BUILD_CORES -C $output/out/Default bt:all

    export CARGO_TARGET_DIR=$output
    export CXX_ROOT_PATH=$staging/bt
    export CROS_SYSTEM_API_ROOT=$staging/system_api
    export CXX_OUTDIR=$output/out/Default
    export GRPC_RUST_PLUGIN_PATH=${grpcio-compiler}/bin/grpc_rust_plugin
    export RUSTFLAGS="-L $output/out/Default -C link-arg=-Wl,--allow-multiple-definition -A improper_ctypes_definitions -A improper_ctypes -A unknown_lints"
    (cd $staging/bt && cargo build --release --offline -j $NIX_BUILD_CORES)
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    install -Dm755 $output/release/btadapterd $out/libexec/bluetooth/btadapterd
    install -Dm755 $output/release/btmanagerd $out/libexec/bluetooth/btmanagerd
    install -Dm755 $output/release/btclient   $out/bin/btclient
    # Codecs out of process (AAC with FFmpeg, LC3 for HFP): btadapterd
    # starts it from beside its own binary (floss-mmc-worker.patch).
    install -Dm755 $output/out/Default/mmc_worker $out/libexec/bluetooth/mmc_worker

    # D-Bus policy and systemd units from floss/build/dpkg/floss/package.
    # btmanagerd starts adapters via `systemctl start btadapterd@<v>_<r>`, so
    # the template unit must keep that name. The NixOS module adds the rest.
    pkgdir=floss/build/dpkg/floss/package
    install -Dm644 $pkgdir/etc/dbus-1/system.d/org.chromium.bluetooth.conf \
      $out/share/dbus-1/system.d/org.chromium.bluetooth.conf
    for u in btmanagerd.service btadapterd@.service; do
      install -Dm644 $pkgdir/lib/systemd/system/$u $out/lib/systemd/system/$u
      substituteInPlace $out/lib/systemd/system/$u \
        --replace-fail /usr/libexec/bluetooth $out/libexec/bluetooth \
        --replace-quiet /usr/bin/rm ${coreutils}/bin/rm
    done
    runHook postInstall
  '';

  doCheck = false;
  dontStrip = false;

  meta = {
    description = "Floss Bluetooth stack (Linux build of the Android Bluetooth stack)";
    homepage = "https://android.googlesource.com/platform/packages/modules/Bluetooth";
    license = lib.licenses.asl20;
    platforms = [ "x86_64-linux" ];
  };
}
