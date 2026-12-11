# libchrome, built like floss/build/dpkg/libchrome (ChromeOS patches plus the
# Debian patch series shipped with Floss).
{ lib, clangStdenv, sources, commonMk, gn, ninja, python3, pkg-config
, modp_b64, abseil-cpp, glib, libevent, dbus, openssl, gtest, double-conversion
, re2, protobuf, libunwind, nss }:

let
  bt = sources.bluetooth;
  debianDir = "${bt}/floss/build/dpkg/libchrome/debian";
  basever = "1094370";
in
clangStdenv.mkDerivation {
  pname = "libchrome";
  version = basever;

  dontUnpack = true;

  nativeBuildInputs = [ gn ninja python3 pkg-config ];
  buildInputs = [
    modp_b64 abseil-cpp glib libevent dbus openssl gtest double-conversion
    re2 protobuf libunwind nss
  ];

  configurePhase = ''
    runHook preConfigure
    mkdir root && cd root
    cp -r ${sources.platform2-libchrome}/common-mk ${sources.platform2-libchrome}/.gn .
    cp -r ${sources.libchrome} libchrome
    chmod -R u+w .

    # ChromeOS' own libchrome patches (all of them, like gen-src-pkg.sh)
    (cd libchrome
     for p in $(ls libchrome_tools/patches/ | grep '\.patch$'); do
       echo "applying libchrome_tools/patches/$p"
       patch --batch -p1 < "libchrome_tools/patches/$p"
     done)
    # Floss' Debian patches
    for p in $(cat ${debianDir}/patches/series); do
      echo "applying debian/$p"
      patch --batch -p1 < ${debianDir}/patches/$p
    done

    patchShebangs common-mk libchrome
    # .gn runs every GN action via script_executable = "/usr/bin/env", which
    # does not exist in the build sandbox (patchShebangs cannot reach it).
    substituteInPlace .gn --replace-fail '"/usr/bin/env"' "\"$(command -v env)\""
    gn gen out/Release --args='
      pkg_config="pkg-config"
      libbase_ver="${basever}"
      platform2_root="'"$PWD"'/"
      platform_subdir="libchrome"
      cc="clang" cxx="clang++" ar="ar"
      external_cxxflags=["-DNDEBUG", "-Wno-unknown-warning-option", "-Wno-unused-command-line-argument", "-Wno-implicit-int-float-conversion"]
      external_ldflags=["-latomic", "-labsl_base"]
      enable_werror=false
      libdir="'"$out"'/lib"
      use={${commonMk.use { mojo = false; crypto = true; dbus = true; timers = true; }}}
    '
    runHook postConfigure
  '';

  buildPhase = ''
    runHook preBuild
    ninja -j$NIX_BUILD_CORES -C out/Release
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    mkdir -p $out/lib/pkgconfig $out/share/libchrome
    cp -P out/Release/lib/libbase*.so $out/lib/
    cp out/Release/libbase*.a $out/lib/ || true
    cp out/Release/obj/libchrome/libchrome*.pc $out/lib/pkgconfig/
    python3 ${debianDir}/install_headers.py "$out/tmp"
    mv $out/tmp/usr/include $out/include
    rm -rf $out/tmp
    echo ${basever} > $out/share/libchrome/BASE_VER
    # The generated .pc files assume /usr.
    for pc in $out/lib/pkgconfig/*.pc; do
      substituteInPlace $pc --replace-quiet /usr/include $out/include
      sed -i "s|^Libs: |Libs: -L$out/lib |" $pc
      # pkgconf ignores Requires.private for --cflags, but libchrome's
      # public headers include dbus, glib, … headers.
      req=$(sed -n 's/^Requires.private: *//p' $pc)
      sed -i -e "s|^Requires: *\(.*\)$|Requires: \1 $req|" -e '/^Requires.private:/d' $pc
    done
    runHook postInstall
  '';

  meta.license = lib.licenses.bsd3;
}
