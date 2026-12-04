//! O motor de revelação para os apps nativos de celular, em Kotlin e em Swift.
//!
//! É a mesma conta do desktop e do site: o [`revelacao_core`] inteiro, exposto
//! por [UniFFI](https://mozilla.github.io/uniffi-rs/). As telas continuam nativas.
//!
//! ## O que fica de cada lado
//!
//! | lado | faz |
//! |---|---|
//! | app | rede, sessão, telas, gestos, o que cada produto grava e como |
//! | aqui | abre o arquivo de pé e em sRGB, aplica os parâmetros na GPU, devolve a prévia e o JPEG |
//!
//! ## O fluxo
//!
//! 1. [`Revelador::abrir`] uma vez, fora da linha da tela: compilar o shader
//!    leva de décimos de segundo a alguns segundos num celular simples.
//! 2. [`Revelador::carregar`] com a cópia de trabalho da foto.
//! 3. [`Revelador::previa`] a cada movimento de um controle: em rascunho
//!    enquanto o dedo arrasta, inteira quando ele solta.
//! 4. [`Revelador::arquivo`] com o original, ao salvar.
//!
//! 🔑 **Nenhuma chamada daqui é para a linha da tela.** Todas bloqueiam até a
//! GPU responder, e duas chamadas ao mesmo [`Revelador`] fazem fila.
//!
//! ⚠️ Não há caminho de CPU para cair (ver [`revelacao_core::Motor::abrir`]):
//! sem GPU que sirva, [`ErroDaRevelacao::SemGpu`], e a edição não é oferecida.
#![deny(missing_docs)]

mod contrato;
mod revelador;

pub use contrato::{Enquadramento, Medidas, Parametros, PerspectivaGuiada, Tamanho};
pub use revelador::{Gpu, Nitidez, Quadro, Revelador, Tempos};

uniffi::setup_scaffolding!();

/// Por que a revelação não saiu.
///
/// Os textos são para o registro de quem depura; a mensagem da tela é do app.
#[derive(Debug, Clone, PartialEq, thiserror::Error, uniffi::Error)]
#[non_exhaustive]
pub enum ErroDaRevelacao {
    /// O aparelho não tem GPU em que o motor abra. Não adianta tentar de novo.
    #[error("nenhuma GPU deste aparelho abre o motor: {motivo}")]
    SemGpu {
        /// O que cada tentativa respondeu.
        motivo: String,
    },
    /// O arquivo não é uma foto que se abra: cortado, vazio ou de outro formato.
    #[error("este arquivo não abriu: {motivo}")]
    Arquivo {
        /// O que o decodificador respondeu.
        motivo: String,
    },
    /// Os parâmetros não são os que o motor conhece.
    #[error("parâmetros recusados: {motivo}")]
    Parametros {
        /// O campo ou o trecho recusado.
        motivo: String,
    },
    /// [`Revelador::previa`] antes de [`Revelador::carregar`].
    #[error("nenhuma foto carregada")]
    SemFoto,
    /// A GPU parou no meio: o app foi para o fundo, faltou memória ou o driver
    /// reiniciou. Solte este [`Revelador`], abra outro e tente de novo.
    #[error("a GPU não terminou a revelação")]
    GpuPerdida,
    /// O JPEG não foi gravado.
    #[error("o JPEG não codificou: {motivo}")]
    Codificar {
        /// O que o codificador respondeu.
        motivo: String,
    },
}

/// Os ajustes no neutro, em JSON por nome. Nem todo neutro é zero: o contraste é
/// multiplicador (1), e as curvas são a diagonal.
#[uniffi::export]
pub fn ajustes_neutros() -> String {
    contrato::ajustes_neutros()
}

/// A geometria de um enquadramento numa foto de `largura × altura`, para a tela
/// desenhar o retângulo e suas alças sem refazer a conta do motor.
#[uniffi::export]
pub fn medidas(enquadramento: Enquadramento, largura: u32, altura: u32) -> Medidas {
    contrato::medidas(&enquadramento, largura, altura)
}

/// A versão do núcleo que está dentro do app, para o registro e para o suporte.
#[uniffi::export]
pub fn versao() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}
