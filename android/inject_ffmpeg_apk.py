#!/usr/bin/env python3
"""把预编译的 ffmpeg .so 注入 cargo-apk 产出的 APK，并移除旧签名。

cargo-apk 0.10 只支持 assets / resources，没有 jni_libs 配置项；
它只会把自己编译的 cdylib 放进 lib/<abi>/。所以 ffmpeg/ffprobe 这类
预编译可执行文件必须在 APK 产出后手动注入 lib/arm64-v8a/。

注入后必须重新 zipalign + apksigner 签名（本脚本只负责改 zip 内容）。
"""
import argparse
import pathlib
import zipfile

SIGNATURE_SUFFIXES = (".SF", ".RSA", ".DSA", ".EC", ".MF")


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("src", type=pathlib.Path, help="cargo-apk 产出的 APK")
    ap.add_argument("dst", type=pathlib.Path, help="注入后的 APK（尚未签名）")
    ap.add_argument("libs", type=pathlib.Path, help="含 *.so 的 jniLibs/arm64-v8a 目录")
    args = ap.parse_args()

    if not args.src.is_file():
        raise SystemExit(f"找不到源 APK: {args.src}")
    if not args.libs.is_dir():
        raise SystemExit(f"找不到 jniLibs 目录: {args.libs}")
    sos = sorted(args.libs.glob("*.so"))
    if not sos:
        raise SystemExit(f"{args.libs} 下没有 .so")

    args.dst.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(args.src) as zin, zipfile.ZipFile(
        args.dst, "w", zipfile.ZIP_DEFLATED
    ) as zout:
        for item in zin.infolist():
            if item.filename.startswith("META-INF/") and item.filename.upper().endswith(
                SIGNATURE_SUFFIXES
            ):
                continue  # 旧签名必须去掉，否则新增条目会让签名失效
            zout.writestr(item, zin.read(item.filename))
        for so in sos:
            # .so 保持 STORED：Android 安装时直接 mmap，不解压
            zout.write(so, f"lib/arm64-v8a/{so.name}", compress_type=zipfile.ZIP_STORED)
            print(f"  + lib/arm64-v8a/{so.name} ({so.stat().st_size} bytes)")

    print(f"注入完成: {args.dst} ({args.dst.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
