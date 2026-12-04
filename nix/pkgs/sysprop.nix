# sysprop_cpp code generator, built like floss/build/dpkg/sysprop.
{ lib, clangStdenv, sources, protobuf, fmt, pkg-config }:

let
  debianDir = "${sources.bluetooth}/floss/build/dpkg/sysprop/debian";
in
clangStdenv.mkDerivation {
  pname = "sysprop";
  version = "0.0.1";

  src = sources.sysprop;

  nativeBuildInputs = [ protobuf pkg-config ];
  buildInputs = [ protobuf fmt ];

  postUnpack = ''
    chmod -R u+w $sourceRoot
    cp -r ${sources.libbase}/include/android-base $sourceRoot/include
    chmod -R u+w $sourceRoot/include
    cat > $sourceRoot/include/android-base/logging.h <<EOF
    #include <iostream>
    #define LOG(x) std::cerr
    #define PLOG(x) std::cerr
    EOF
    for f in file strings stringprintf posix_strerror_r result; do
      cp ${sources.libbase}/$f.cpp $sourceRoot/
    done
  '';

  # The Debian patch series from floss/build/dpkg/sysprop is already
  # upstream at the pinned tag (android-17.0.0_r2), so none is applied.

  buildPhase = ''
    runHook preBuild
    protoc --proto_path=. --cpp_out=. sysprop.proto
    objs=""
    for f in CppMain CppGen Common CodeWriter sysprop.pb file strings stringprintf result; do
      src=$f.cpp; [ -e $src ] || src=$f.cc
      $CXX -std=c++23 -Iinclude -I. -c $src -o $f.o
      objs="$objs $f.o"
    done
    $CXX -std=c++23 -Iinclude -I. -D_POSIX_C_SOURCE=200112L -c posix_strerror_r.cpp -o posix_strerror_r.o
    $CXX $objs posix_strerror_r.o -o sysprop_cpp \
      $(pkg-config --libs protobuf 2>/dev/null || echo -lprotobuf) -lfmt
    runHook postBuild
  '';

  installPhase = ''
    install -Dm755 sysprop_cpp $out/bin/sysprop_cpp
  '';

  meta.license = lib.licenses.asl20;
}
