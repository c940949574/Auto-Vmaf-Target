#!/usr/bin/env bash
# 在 CI 上交叉编译 Android arm64 的 ffmpeg / ffprobe。
# 关键：libvmaf 3.x 把 v1 模型编译进库，运行时用 model=version=vmaf_v1.0.16_3d0h 即可，
#       不需要外部模型文件；xpsnr 是 FFmpeg 原生滤镜，不需要额外库。
set -euo pipefail

NDK="${ANDROID_NDK_ROOT:?ANDROID_NDK_ROOT 未设置}"
HOST=aarch64-linux-android
API=28
TOOLCHAIN="$NDK/toolchains/llvm/prebuilt/linux-x86_64/bin"
# 脚本从 android/ 目录执行（CI 里 working-directory: android）
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PREFIX="$ROOT/android/prefix"
OUT="$ROOT/android/jniLibs/arm64-v8a"

mkdir -p "$PREFIX/lib" "$PREFIX/include" "$OUT"

export CC="$TOOLCHAIN/$HOST$API-clang"
export CXX="$TOOLCHAIN/$HOST$API-clang++"
export AR="$TOOLCHAIN/llvm-ar"
export RANLIB="$TOOLCHAIN/llvm-ranlib"
export SYSROOT="$NDK/toolchains/llvm/prebuilt/linux-x86_64/sysroot"
# 不能给 CFLAGS 加 -static：FFmpeg configure 会继承它，导致所有链接测试
# 都走静态模式，而 --extra-libs 里的 -lc++_shared 是动态库，静态模式下
# 连空 main 都会链接失败（ld.lld 不报具体符号）。
export CFLAGS="-O2 -fPIC"
export CXXFLAGS="-O2 -fPIC"
# NDK 的 CMake toolchain 把 CMAKE_AR 写成裸名 llvm-ar；
# 必须把 toolchain bin 加进 PATH，否则 SVT-AV1 静态库链接时找不到它。
export PATH="$TOOLCHAIN:$PATH"
# FFmpeg configure 用 pkg-config 找 libvmaf / SVT-AV1 的 .pc 文件
export PKG_CONFIG_PATH="$PREFIX/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
# .pc 文件里的 prefix 已是本机绝对路径（$PREFIX），不能再映射到 Android sysroot，
# 否则 pkg-config 会去找 $SYSROOT/home/runner/... 从而找不到库
export PKG_CONFIG_SYSROOT_DIR=""

fetch() {
  local url="$1" dest="$2"
  if [ ! -f "$dest" ]; then
    echo "下载 $url"
    curl -fsSL "$url" -o "$dest"
  fi
}

# ---------- libsvm（libvmaf 依赖） ----------
fetch "https://github.com/cjlin1/libsvm/archive/refs/tags/v331.tar.gz" libsvm.tar.gz
[ -d libsvm-331 ] || tar xzf libsvm.tar.gz
"$CXX" -O2 -fPIC -c libsvm-331/svm.cpp -o libsvm-331/svm.o
"$AR" rcs "$PREFIX/lib/libsvm.a" libsvm-331/svm.o

# ---------- libvmaf 3.2.1 ----------
fetch "https://github.com/Netflix/vmaf/archive/refs/tags/v3.2.1.tar.gz" vmaf.tar.gz
[ -d vmaf-3.2.1 ] || tar xzf vmaf.tar.gz
# libvmaf 3.x 用 meson（不是 CMake），模型编译进库
meson setup vmaf-build vmaf-3.2.1/libvmaf \
  --prefix="$PREFIX" --default-library=static \
  -Denable_tests=false -Denable_docs=false -Denable_float=true \
  --cross-file=/dev/stdin <<EOF
[binaries]
c = '$CC'
cpp = '$CXX'
ar = '$AR'
strip = '$TOOLCHAIN/llvm-strip'
pkgconfig = 'pkg-config'

[host_machine]
system = 'android'
cpu_family = 'aarch64'
cpu = 'aarch64'
endian = 'little'

[built-in options]
c_args = ['-O2', '-fPIC']
cpp_args = ['-O2', '-fPIC']
EOF
meson compile -C vmaf-build -j"$(nproc)"
meson install -C vmaf-build

# ---------- dav1d（AV1 软件解码，VMAF 比对必需） ----------
# 我们压的是 AV1，比对时要解码参考/压制片段。FFmpeg 自带的 av1 原生解码器
# 在 MuMu 的 arm64 翻译层上报 "Function not implemented"（硬件路径不可用），
# 而 PC 版 BtbN 构建带的是 dav1d。这里交叉编译 dav1d 给 ffmpeg 用。
fetch "https://code.videolan.org/videolan/dav1d/-/archive/1.4.0/dav1d-1.4.0.tar.gz" dav1d.tar.gz
[ -d dav1d-1.4.0 ] || tar xzf dav1d.tar.gz
meson setup dav1d-build dav1d-1.4.0 \
  --prefix="$PREFIX" --default-library=static \
  -Denable_tests=false -Denable_tools=false -Denable_docs=false \
  --cross-file=/dev/stdin <<EOF
[binaries]
c = '$CC'
cpp = '$CXX'
ar = '$AR'
strip = '$TOOLCHAIN/llvm-strip'
pkgconfig = 'pkg-config'

[host_machine]
system = 'android'
cpu_family = 'aarch64'
cpu = 'aarch64'
endian = 'little'

[built-in options]
c_args = ['-O2', '-fPIC']
EOF
meson compile -C dav1d-build -j"$(nproc)"
meson install -C dav1d-build

# ---------- SVT-AV1 2.3.0 ----------
fetch "https://gitlab.com/AOMediaCodec/SVT-AV1/-/archive/v2.3.0/SVT-AV1-v2.3.0.tar.gz" svt.tar.gz
[ -d SVT-AV1-v2.3.0 ] || tar xzf svt.tar.gz
cmake -G Ninja -S SVT-AV1-v2.3.0 -B svt-build \
  -DCMAKE_TOOLCHAIN_FILE="$NDK/build/cmake/android.toolchain.cmake" \
  -DANDROID_ABI=arm64-v8a -DANDROID_PLATFORM=android-$API \
  -DCMAKE_AR="$TOOLCHAIN/llvm-ar" -DCMAKE_RANLIB="$TOOLCHAIN/llvm-ranlib" \
  -DCMAKE_C_COMPILER_AR="$TOOLCHAIN/llvm-ar" \
  -DCMAKE_INSTALL_PREFIX="$PREFIX" \
  -DBUILD_SHARED_LIBS=OFF -DSVT_AV1_LTO=OFF
# SVT-AV1 的 CMakeLists.txt 第 201 行把 CMAKE_AR 硬编码成裸名 `llvm-ar`
# （find_program 找到完整路径却不用），生成的构建脚本里就是裸名，PATH 有时解析不到。
# 这里直接把构建脚本里的裸名换成 NDK 的绝对路径，是唯一稳定解法。
for f in svt-build/build.ninja svt-build/CMakeFiles/rules.ninja \
         svt-build/Makefile svt-build/CMakeFiles/SvtAv1Enc.dir/build.make; do
  [ -f "$f" ] || continue
  sed -i "s|llvm-ar|$TOOLCHAIN/llvm-ar|g; s|llvm-ranlib|$TOOLCHAIN/llvm-ranlib|g" "$f"
done
mkdir -p SVT-AV1-v2.3.0/Bin/Release SVT-AV1-v2.3.0/Bin/RelWithDebInfo \
         svt-build/Bin/Release svt-build/Bin/RelWithDebInfo
if ! cmake --build svt-build -j"$(nproc)"; then
  echo "=== SVT 失败，目录结构 ==="
  find SVT-AV1-v2.3.0/Bin svt-build/Bin -maxdepth 3 2>/dev/null | head -30
  exit 1
fi
cmake --install svt-build

# ---------- FFmpeg ----------
# FFmpeg 7.1 的检测用到 C23 的 stdbit.h，NDK clang 不带；用 7.0.2
fetch "https://ffmpeg.org/releases/ffmpeg-7.0.2.tar.xz" ffmpeg.tar.xz
[ -d ffmpeg-7.0.2 ] || tar xJf ffmpeg.tar.xz
cd ffmpeg-7.0.2
echo "=== pkg-config 自检 ==="
PKG_CONFIG_PATH="$PREFIX/lib/pkgconfig" pkg-config --modversion SvtAv1Enc 2>&1 || true
PKG_CONFIG_PATH="$PREFIX/lib/pkgconfig" pkg-config --libs SvtAv1Enc 2>&1 || true
PKG_CONFIG_PATH="$PREFIX/lib/pkgconfig" pkg-config --modversion libvmaf 2>&1 || true

# libvmaf 内含 C++ 的 libsvm，必须链接 NDK 的 libc++；
# -lc++_static 这个短名在 NDK sysroot 下解析不到，直接给静态库绝对路径。
# 另外不要给 extra-ldflags 加 -static：FFmpeg 默认加 -fPIE -pie，两者冲突。
CXX_LIB_DIR="$SYSROOT/usr/lib/aarch64-linux-android"
if ! ./configure \
  --target-os=android --arch=aarch64 --cpu=armv8-a \
  --cross-prefix="$TOOLCHAIN/$HOST-" \
  --cc="$CC" --cxx="$CXX" --nm="$TOOLCHAIN/llvm-nm" \
  --ar="$TOOLCHAIN/llvm-ar" --ranlib="$TOOLCHAIN/llvm-ranlib" \
  --strip="$TOOLCHAIN/llvm-strip" \
  --sysroot="$SYSROOT" \
  --extra-cflags="-I$PREFIX/include" \
  --extra-ldflags="-L$PREFIX/lib" \
  --extra-libs="-lm -lc++_shared" \
  --pkg-config="$(command -v pkg-config)" \
  --pkg-config-flags="--static" \
  --enable-static --disable-shared --disable-doc \
  --enable-gpl --enable-version3 \
  --enable-libvmaf --enable-libsvtav1 --enable-libdav1d \
  --enable-filter=xpsnr --enable-filter=ssim \
  --enable-encoder=libsvtav1 \
  --enable-decoder=libdav1d \
  --enable-protocol=file --enable-demuxer=matroska,mov,flv \
  --enable-muxer=matroska,null; then
  echo "=== FFmpeg configure 失败，config.log 最后 40 行 ==="
  tail -40 ffbuild/config.log 2>/dev/null || echo "无 config.log"
  exit 1
fi
if ! make -j"$(nproc)"; then
  echo "=== FFmpeg make 失败 ==="
  tail -60 ffbuild/config.log 2>/dev/null
  exit 1
fi

# 可执行文件必须改名 .so 放进 jniLibs：
# Android 只允许从 nativeLibraryDir 执行代码，assets/filesDir + chmod 在 10+ 已失效。
cp ffmpeg "$OUT/libffmpeg.so"
cp ffprobe "$OUT/libffprobe.so"
# libvmaf 的 libsvm 依赖 libc++，用动态链接就必须在 APK 里带上它
cp "$CXX_LIB_DIR/libc++_shared.so" "$OUT/libc++_shared.so"
ls -lh "$OUT"
