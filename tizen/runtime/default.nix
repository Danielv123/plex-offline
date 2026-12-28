# These programs run only in the app. No tools or services are installed on the TV.
{ pkgs, loader }:
let
  inherit (pkgs) fetchurl;
  inherit (loader.lib) toolchain glibcCheck tv;
  check = ''
    tv-glibc-check ${tv.glibc} "$out/bin"
    for bin in "$out"/bin/*; do
      readelf -hW "$bin" | grep -q 'soft-float ABI'
      if readelf -lW "$bin" | grep -q ' TLS '; then
        echo "Program has static TLS and cannot start in the application loader" >&2
        exit 1
      fi
    done
  '';
  quickjs = pkgs.stdenv.mkDerivation {
    pname = "tv-quickjs";
    version = "2026-06-04";
    src = fetchurl {
      url = "https://bellard.org/quickjs/quickjs-2026-06-04.tar.xz";
      sha256 = "b376e839b322978313d929fd20663b11ba58b75df5a46c126dd19ea2fa70ad2a";
    };
    nativeBuildInputs = [ toolchain glibcCheck pkgs.binutils ];
    TAR_OPTIONS = "--no-same-owner";
    dontFixup = true;
    buildPhase = ''
      # Generate the REPL on the build machine. Compile only the interpreter for ARM.
      make -j$NIX_BUILD_CORES repl.c
      tv-cc -O2 -fPIE -pie -s -D_GNU_SOURCE -DCONFIG_VERSION='"2026-06-04"' \
        qjs.c repl.c quickjs.c dtoa.c libregexp.c libunicode.c cutils.c quickjs-libc.c \
        -o qjs -lm -ldl -lpthread
    '';
    installPhase = ''
      install -Dm755 qjs $out/bin/qjs
      install -Dm644 LICENSE $out/LICENSE
      ${check}
    '';
  };
  ffmpeg = pkgs.stdenv.mkDerivation {
    pname = "tv-ffmpeg";
    version = "8.1.4";
    src = fetchurl {
      url = "https://ffmpeg.org/releases/ffmpeg-8.1.4.tar.xz";
      sha256 = "8155bdaf6640bfcec206d543a152832d1737a225eb64edf7d9e4f912f0f04bac";
    };
    nativeBuildInputs = [ toolchain glibcCheck pkgs.binutils pkgs.perl pkgs.pkg-config ];
    TAR_OPTIONS = "--no-same-owner";
    dontFixup = true;
    configurePhase = ''
      # Only local MP4 track copying. The TV handles decoding.
      ./configure --enable-cross-compile --target-os=linux --arch=arm --cpu=cortex-a15 \
        --cc=tv-cc --cxx=tv-c++ --ar=tv-ar --ranlib=tv-ranlib --host-cc=cc \
        --disable-asm --disable-autodetect --disable-everything --disable-debug \
        --disable-doc --disable-network --disable-programs --enable-pthreads \
        --enable-small --enable-pic --enable-ffmpeg --enable-protocol=file \
        --enable-demuxer=mov --enable-muxer=mp4 --enable-parser=aac,h264 \
        --enable-bsf=aac_adtstoasc --extra-ldflags="-pie -s"
      # The target's older glibc exports sysctl but Zig has no sys/sysctl.h.
      sed -i 's/^#define HAVE_SYSCTL 1$/#define HAVE_SYSCTL 0/' config.h
    '';
    buildPhase = "make -j$NIX_BUILD_CORES ffmpeg_g";
    installPhase = ''
      install -Dm755 ffmpeg_g $out/bin/ffmpeg
      install -Dm644 COPYING.LGPLv2.1 $out/LICENSE
      ${check}
    '';
  };
  python = fetchurl {
    url = "https://github.com/TizenForge/sshd/releases/download/v0.2.0/io.github.tizenforge.sshd.tools.python3.tpk";
    sha256 = "cbc969b66644769106519337f97fcb53fbe7bdcda860c1fdee0c371b7109974e";
  };
  ytdlp = fetchurl {
    url = "https://github.com/yt-dlp/yt-dlp/releases/download/2026.12.12/yt-dlp";
    sha256 = "64dc23fcd1838b1c085d20b4e60c63add7d8847f93348f58f28dc91ddf9a07cf";
  };
  ytdlpLicense = fetchurl {
    url = "https://raw.githubusercontent.com/yt-dlp/yt-dlp/2026.12.12/LICENSE";
    sha256 = "7e12e5df4bae12cb21581ba157ced20e1986a0508dd10d0e8a4ab9a4cf94e85c";
  };
in
pkgs.runCommand "tv-video-runtime" { nativeBuildInputs = [ pkgs.unzip ]; } ''
  # The Python tools TPK contains the ARM interpreter built for TizenForge.
  # Only its interpreter, standard library and notices are extracted.
  unzip -q ${python} 'shared/res/app/bin/python3' 'shared/res/app/lib/*' 'res/licenses/*'
  mkdir -p $out/runtime $out/notices
  cp -R shared/res/app/{bin,lib} $out/runtime/
  chmod -R u+w $out/runtime
  rm -r $out/runtime/lib/python3.14/{site-packages,ensurepip}
  cp -R res/licenses $out/notices/python
  cp ${quickjs}/bin/qjs ${ffmpeg}/bin/ffmpeg $out/runtime/bin/
  cp ${ytdlp} $out/runtime/yt-dlp
  cp ${./resolve.py} $out/runtime/resolve.py
  cp ${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt $out/runtime/roots.pem
  cp ${quickjs}/LICENSE $out/notices/QuickJS.txt
  cp ${ffmpeg}/LICENSE $out/notices/FFmpeg.txt
  cp ${ytdlpLicense} $out/notices/yt-dlp.txt
  cp ${./NOTICE} $out/notices/SOURCES.txt
''
