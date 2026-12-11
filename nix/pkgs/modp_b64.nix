# modp_b64, built with ChromeOS common-mk like floss/build/dpkg/modp_b64.
{ lib, clangStdenv, sources, commonMk, gn, ninja, python3, pkg-config }:

let
  commonMkUse = commonMk.use { mojo = false; crypto = true; dbus = true; timers = true; };
in
clangStdenv.mkDerivation {
  pname = "modp_b64";
  version = "0.0.1";

  srcs = [ ];
  dontUnpack = true;

  nativeBuildInputs = [ gn ninja python3 pkg-config ];

  configurePhase = ''
    runHook preConfigure
    mkdir root && cd root
    cp -r ${sources.platform2}/common-mk ${sources.platform2}/.gn .
    cp -r ${sources.modp_b64} modp_b64
    chmod -R u+w .
    patchShebangs common-mk
    # .gn runs every GN action via script_executable = "/usr/bin/env", which
    # does not exist in the build sandbox (patchShebangs cannot reach it).
    substituteInPlace .gn --replace-fail '"/usr/bin/env"' "\"$(command -v env)\""
    gn gen out/Release --args='
      pkg_config="pkg-config"
      platform2_root="'"$PWD"'/"
      platform_subdir="modp_b64"
      cc="clang" cxx="clang++" ar="ar"
      enable_werror=false
      libdir="'"$out"'/lib"
      use={${commonMkUse}}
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
    mkdir -p $out/lib/pkgconfig $out/include
    cp -r modp_b64/modp_b64 $out/include/
    cp out/Release/libmodp_b64.a $out/lib/
    cp out/Release/obj/modp_b64/libmodp_b64.pc $out/lib/pkgconfig/
    runHook postInstall
  '';

  meta.license = lib.licenses.bsd3;
}
