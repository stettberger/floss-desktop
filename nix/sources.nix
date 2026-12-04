# Pinned upstream sources. Floss itself is pinned to an Android release tag;
# the helper repos use the revisions Floss' build.py / dpkg scripts pin.
{ fetchgit }:

let
  aosp = "https://android.googlesource.com";
  cros = "https://chromium.googlesource.com";
in
{
  # packages/modules/Bluetooth @ android-17.0.0_r2
  bluetooth = fetchgit {
    url = "${aosp}/platform/packages/modules/Bluetooth";
    rev = "7b79fed755a8431b61c86e899833e188a9999aba";
    hash = "sha256-wdgtPgK5YjTnHwx9G8xrrWaGspTQ00MsvCAEzkesp8Q=";
  };

  # platform2: only common-mk, system_api and .gn are needed.
  # COMMON_MK_COMMIT from build.py.
  platform2 = fetchgit {
    url = "${cros}/chromiumos/platform2";
    rev = "d014d561eaf5ece08166edd98b10c145ef81312d";
    sparseCheckout = [ "common-mk" "system_api" ];
    hash = "sha256-VPVPYk3UYAHPHT7fsvddmfAeN5N8Fs3zKqSJyAdA0ps=";
  };

  # Pinned in floss/build/dpkg/libchrome/gen-src-pkg.sh
  platform2-libchrome = fetchgit {
    url = "${cros}/chromiumos/platform2";
    rev = "a50a38e57053510332e3fe2ba116c0a7952ad511";
    sparseCheckout = [ "common-mk" ];
    hash = "sha256-QxjC1GJ/SmxsmqGs6rvvjXpAVt/kT76HpmUmJjlcqGg=";
  };

  libchrome = fetchgit {
    url = "${cros}/chromiumos/platform/libchrome";
    rev = "0519670b5b553bdb42e22d05448358a312c5e78e";
    hash = "sha256-+sWRqHEXV/VAZK0kX8WnT0c4Wwd1LYJ4ZSUnkf351c0=";
  };

  # branch release-R110-15278.B
  modp_b64 = fetchgit {
    url = "${cros}/aosp/platform/external/modp_b64";
    rev = "68a503fff7af8fbf6f78cd496830813d41150817";
    hash = "sha256-q73FLk6Rs8tb5CmfxgVpOUErJZ93EZnFS8RfUwIZsYI=";
  };

  libbase = fetchgit {
    url = "${aosp}/platform/system/libbase";
    rev = "fb6ac5c11eca32643491c8132575f33418d7f545";
    hash = "sha256-R4rDYVOk1drvGXTZVOKQ5m32xQ8NoBdhp8rBgFLRkxI=";
  };

  sysprop = fetchgit {
    url = "${aosp}/platform/system/tools/sysprop";
    rev = "5fe4c7efe2cda286f3e129b08471a3d4616846f5";
    hash = "sha256-pfOp5U7TvNWuk2937GiGJ2zGQuJAWPlYE+VH1btdaf0=";
  };

  proto_logging = fetchgit {
    url = "${aosp}/platform/frameworks/proto_logging";
    rev = "ba3dc0b9e5161d90ae864fff020ce3f3f5da36b8";
    sparseCheckout = [ "stats" ];
    hash = "sha256-UFXTpga+f0nXAAHY6f10GL0eaexC+vtm+Hea6Y3ezWo=";
  };

  # aconfig rev pinned in floss/build/Dockerfile
  android-build = fetchgit {
    url = "${aosp}/platform/build";
    rev = "8f9ca8075f90165f2a44b4d582cc85ae0be9fc72";
    sparseCheckout = [ "tools/aconfig" ];
    hash = "sha256-4Sd38+/NjOtUfncV4qza0eh9t22B6PSW3y9NGcUJuRg=";
  };
}
