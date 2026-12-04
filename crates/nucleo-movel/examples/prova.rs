//! A prova no aparelho: quanto custa abrir, mover um controle e salvar.
//!
//! ```sh
//! cargo build --release --target aarch64-linux-android -p nucleo-movel --example prova
//! adb push target/aarch64-linux-android/release/examples/prova foto.jpg /data/local/tmp/
//! adb shell /data/local/tmp/prova /data/local/tmp/foto.jpg
//! ```
#![allow(clippy::print_stdout)]

use std::time::Instant;

use nucleo_movel::{Enquadramento, Nitidez, Parametros, Revelador};

/// A maior memória que o processo já usou e a de agora, em MB (Linux e Android).
fn memoria() -> String {
    let texto = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let campo = |nome: &str| {
        texto
            .lines()
            .find(|l| l.starts_with(nome))
            .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
            .map_or("?".into(), |kb| (kb / 1024).to_string())
    };
    format!("{} MB agora, {} MB no pico", campo("VmRSS"), campo("VmHWM"))
}

fn com(ajustes: &str, angulo: f32) -> Parametros {
    Parametros {
        ajustes: ajustes.into(),
        enquadramento: Enquadramento {
            angulo,
            ..Default::default()
        },
        locais: None,
    }
}

fn main() {
    let caminho = std::env::args().nth(1).expect("prova <foto.jpg> [lado...]");
    let lados: Vec<u32> = std::env::args()
        .skip(2)
        .filter_map(|l| l.parse().ok())
        .collect();
    let lados = if lados.is_empty() {
        vec![1280, 2048]
    } else {
        lados
    };
    let original = std::fs::read(caminho).expect("a foto");
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;

    let t = Instant::now();
    let r = match Revelador::abrir() {
        Ok(r) => r,
        Err(erro) => {
            println!("{erro}");
            std::process::exit(1);
        }
    };
    println!(
        "abrir o motor: {:.0} ms — {:?} — {}",
        ms(t),
        r.gpu(),
        memoria()
    );

    for lado in lados {
        let t = Instant::now();
        let tamanho = r.carregar(original.clone(), lado).expect("carregar");
        println!(
            "\nprévia {}×{}: carregar {:.0} ms",
            tamanho.largura,
            tamanho.altura,
            ms(t)
        );
        for (nome, nitidez, extra) in [
            ("rascunho, só cor", Nitidez::Rascunho, ""),
            (
                "rascunho, sombras e realces",
                Nitidez::Rascunho,
                r#","shadows":40,"highlights":-30"#,
            ),
            ("só cor", Nitidez::Inteira, ""),
            (
                "sombras e realces",
                Nitidez::Inteira,
                r#","shadows":40,"highlights":-30"#,
            ),
            (
                "claridade, nitidez e grão",
                Nitidez::Inteira,
                r#","clarity":0.3,"sharpen_amount":40,"grain_amount":20"#,
            ),
        ] {
            let mut tempos: Vec<f64> = (0..15)
                .map(|i| {
                    let p = com(
                        &format!(r#"{{"exposure":{},"processo":1{extra}}}"#, i as f32 / 20.0),
                        0.0,
                    );
                    let t = Instant::now();
                    r.previa(&p, true, nitidez).expect("prévia");
                    ms(t)
                })
                .collect();
            let primeira = tempos.remove(0);
            tempos.sort_by(f64::total_cmp);
            println!(
                "  {nome}: primeira {primeira:.0} ms, mediana {:.0} ms, pior {:.0} ms ({:?})",
                tempos[tempos.len() / 2],
                tempos[tempos.len() - 1],
                r.tempos()
            );
        }
        println!("  {}", memoria());
    }

    for lado in [Some(3000), None] {
        let t = Instant::now();
        let p = com(
            r#"{"exposure":0.3,"shadows":40,"clarity":0.2,"processo":1}"#,
            1.5,
        );
        match r.arquivo(original.clone(), &p, 92, lado) {
            Ok(jpeg) => {
                println!(
                    "\narquivo em {lado:?}: {:.0} ms, {} KB — {}",
                    ms(t),
                    jpeg.len() / 1024,
                    memoria()
                );
                // Para comparar o arquivo do aparelho com o do computador.
                if let Ok(saida) = std::env::var("PROVA_SAIDA") {
                    std::fs::write(saida, jpeg).expect("gravar a saída");
                }
            }
            Err(erro) => println!("\narquivo em {lado:?}: {erro}"),
        }
    }
}
