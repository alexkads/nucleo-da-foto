//! Gera o Kotlin e o Swift a partir da biblioteca compilada — ver
//! `scripts/construir-movel.sh`.

fn main() {
    uniffi::uniffi_bindgen_main()
}
