#!/usr/bin/env bash
# Monta os pacotes do nucleo-movel para os apps nativos de celular.
#
# Uso: scripts/construir-movel.sh android   (o AAR: Kotlin + arm64-v8a e x86_64)
#      scripts/construir-movel.sh apple     (o XCFramework + o Swift; só no Mac)
#
# O que sai:
#   movel/android/build/outputs/aar/nucleo-movel-release.aar
#   movel/apple/build/NucleoDaFotoFFI.xcframework.zip e NucleoDaFoto.swift
#
# 🔑 Quem compila o app não tem Rust: os pacotes vão como anexo da versão no
# GitHub, e o app os baixa presos à tag.
set -euo pipefail
cd "$(dirname "$0")/.."

ALVO="${1:-}"
DESTINO="${CARGO_TARGET_DIR:-target}"
TRABALHOS="${TRABALHOS:-4}"

# O gerador lê a biblioteca compilada para esta máquina: os metadados do UniFFI
# estão nela, e assim o Kotlin e o Swift nunca descasam do Rust.
gerar() { # linguagem, pasta
    cargo build -j "$TRABALHOS" -p nucleo-movel --features ligacoes
    local biblioteca
    biblioteca="$(find "$DESTINO/debug" -maxdepth 1 -name 'libnucleo_movel.dylib' -o -maxdepth 1 -name 'libnucleo_movel.so' | head -1)"
    rm -rf "$2"
    "$DESTINO/debug/gerar-ligacoes" generate "$biblioteca" --language "$1" --out-dir "$2" --no-format
}

android() {
    local sdk="${ANDROID_HOME:-$HOME/Library/Android/sdk}"
    local ndk="${ANDROID_NDK_HOME:-$(ls -d "$sdk"/ndk/* 2>/dev/null | sort -V | tail -1)}"
    [[ -d "$ndk" ]] || { echo "falta o NDK do Android: defina ANDROID_NDK_HOME" >&2; exit 1; }
    local ferramentas
    ferramentas="$(echo "$ndk"/toolchains/llvm/prebuilt/*/bin)"
    local gerado=movel/android/build/gerado
    rm -rf "$gerado"

    gerar kotlin "$gerado/kotlin"
    local par alvo abi maiusculo
    for par in aarch64-linux-android:arm64-v8a x86_64-linux-android:x86_64; do
        alvo="${par%%:*}" abi="${par##*:}"
        rustup target add "$alvo" >/dev/null 2>&1 || true
        maiusculo="$(echo "$alvo" | tr 'a-z-' 'A-Z_')"
        # 🚨 Páginas de 16 KB: o Android 15 tem aparelho em que a biblioteca
        # alinhada a 4 KB não carrega, e a Google Play recusa o app.
        env "CARGO_TARGET_${maiusculo}_LINKER=$ferramentas/${alvo}26-clang" \
            "CARGO_TARGET_${maiusculo}_RUSTFLAGS=-C link-arg=-Wl,-z,max-page-size=16384" \
            "CC_${alvo//-/_}=$ferramentas/${alvo}26-clang" \
            "AR_${alvo//-/_}=$ferramentas/llvm-ar" \
            cargo build -j "$TRABALHOS" --release --lib --target "$alvo" -p nucleo-movel
        mkdir -p "$gerado/jni/$abi"
        "$ferramentas/llvm-strip" --strip-unneeded -o "$gerado/jni/$abi/libnucleo_movel.so" \
            "$DESTINO/$alvo/release/libnucleo_movel.so"
        if "$ferramentas/llvm-readelf" -lW "$gerado/jni/$abi/libnucleo_movel.so" |
            awk '$1 == "LOAD" && $NF != "0x4000" { torto = 1 } END { exit !torto }'; then
            echo "🚨 $abi não saiu alinhada a 16 KB" >&2
            exit 1
        fi
    done

    ANDROID_HOME="$sdk" movel/android/gradlew -p movel/android --console=plain -q assembleRelease
    ls -lh movel/android/build/outputs/aar/nucleo-movel-release.aar
}

apple() {
    local saida=movel/apple/build
    rm -rf "$saida"
    gerar swift "$saida/gerado"
    local alvo
    for alvo in aarch64-apple-ios aarch64-apple-ios-sim aarch64-apple-darwin; do
        rustup target add "$alvo" >/dev/null 2>&1 || true
        IPHONEOS_DEPLOYMENT_TARGET=17.0 MACOSX_DEPLOYMENT_TARGET=14.0 \
            cargo build -j "$TRABALHOS" --release --lib --target "$alvo" -p nucleo-movel
    done
    mkdir -p "$saida/cabecalhos"
    cp "$saida"/gerado/*.h "$saida/cabecalhos/"
    cp "$saida"/gerado/*.modulemap "$saida/cabecalhos/module.modulemap"
    cp "$saida"/gerado/*.swift "$saida/"
    local bibliotecas=()
    for alvo in aarch64-apple-ios aarch64-apple-ios-sim aarch64-apple-darwin; do
        bibliotecas+=(-library "$DESTINO/$alvo/release/libnucleo_movel.a" -headers "$saida/cabecalhos")
    done
    xcodebuild -create-xcframework "${bibliotecas[@]}" -output "$saida/NucleoDaFotoFFI.xcframework"
    (cd "$saida" && zip -qr NucleoDaFotoFFI.xcframework.zip NucleoDaFotoFFI.xcframework)
    ls -lh "$saida/NucleoDaFotoFFI.xcframework.zip"
}

case "$ALVO" in
    android) android ;;
    apple) apple ;;
    *) sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
esac
