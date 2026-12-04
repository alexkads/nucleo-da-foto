//! O que atravessa a fronteira e não precisa de GPU: os parâmetros, a geometria
//! e o arquivo. Tudo aqui roda em `cargo test`, em qualquer máquina.

use image::DynamicImage;
use revelacao_core::perspectiva::Perspectiva;
use revelacao_core::{Ajustes, Corte, ParametrosLocais};

use crate::ErroDaRevelacao;

/// O enquadramento: espelhos, giro de 90°, endireitamento e recorte, nessa ordem.
///
/// Valor fora da faixa entra corrigido, e não vira erro — o mesmo tratamento do
/// desktop e do site (`Corte::novo`).
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct Enquadramento {
    /// Canto esquerdo do recorte, de 0 a 1, no espaço já girado.
    #[uniffi(default = 0.0)]
    pub x: f32,
    /// Canto de cima do recorte, de 0 a 1, no espaço já girado.
    #[uniffi(default = 0.0)]
    pub y: f32,
    /// Largura do recorte, de 0 a 1; neutro 1.
    #[uniffi(default = 1.0)]
    pub largura: f32,
    /// Altura do recorte, de 0 a 1; neutro 1.
    #[uniffi(default = 1.0)]
    pub altura: f32,
    /// Quartos de volta no sentido horário; negativo gira ao contrário.
    #[uniffi(default = 0)]
    pub giro_90: i32,
    /// O endireitamento, em graus, de −45 a 45.
    #[uniffi(default = 0.0)]
    pub angulo: f32,
    /// Espelhar na horizontal.
    #[uniffi(default = false)]
    pub espelho_h: bool,
    /// Espelhar na vertical.
    #[uniffi(default = false)]
    pub espelho_v: bool,
    /// A correção de perspectiva, quando a foto já veio com uma. `None` é sem correção.
    #[uniffi(default = None)]
    pub perspectiva: Option<PerspectivaGuiada>,
}

impl Default for Enquadramento {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            largura: 1.0,
            altura: 1.0,
            giro_90: 0,
            angulo: 0.0,
            espelho_h: false,
            espelho_v: false,
            perspectiva: None,
        }
    }
}

impl Enquadramento {
    /// O [`Corte`] do motor. Número que não é finito vira o neutro: um `NaN` aqui
    /// apagaria a foto.
    pub(crate) fn corte(&self) -> Corte {
        let finito = |v: f32, neutro: f32| if v.is_finite() { v } else { neutro };
        let corte = Corte::novo(
            finito(self.x, 0.0),
            finito(self.y, 0.0),
            finito(self.largura, 1.0),
            finito(self.altura, 1.0),
            // Cinco quartos são um: o app soma giros sem precisar reduzir.
            self.giro_90.rem_euclid(4),
            finito(self.angulo, 0.0),
            self.espelho_h,
            self.espelho_v,
        );
        match &self.perspectiva {
            None => corte,
            Some(p) => corte.com_perspectiva(Perspectiva::nova(
                [finito(p.rx, 0.0), finito(p.ry, 0.0), finito(p.rz, 0.0)],
                finito(p.foco, revelacao_core::perspectiva::F0 as f32),
                finito(p.vertical, 0.0),
                finito(p.horizontal, 0.0),
            )),
        }
    }
}

/// A perspectiva já resolvida pelas guias do desktop. O celular a aplica e a
/// devolve como veio; quem a desenha é o desktop.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct PerspectivaGuiada {
    /// Rotação em X, em graus.
    pub rx: f32,
    /// Rotação em Y, em graus.
    pub ry: f32,
    /// Rotação em Z, em graus.
    pub rz: f32,
    /// O foco da câmera, em larguras da foto.
    pub foco: f32,
    /// O ajuste manual na vertical, em graus.
    pub vertical: f32,
    /// O ajuste manual na horizontal, em graus.
    pub horizontal: f32,
}

/// Os parâmetros de uma revelação.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct Parametros {
    /// Os ajustes em JSON por nome, só com os que saem do neutro ou com todos.
    ///
    /// O que falta é o neutro. Nome que o motor não conhece é ignorado: quem
    /// grava é o app, e ele guarda o que não entende.
    pub ajustes: String,
    /// O enquadramento.
    pub enquadramento: Enquadramento,
    /// As máscaras e os retoques, no JSON que o desktop grava. `None` é sem eles.
    #[uniffi(default = None)]
    pub locais: Option<String>,
}

/// Os parâmetros lidos e conferidos, prontos para o motor.
#[derive(Debug)]
pub(crate) struct Lidos {
    pub ajustes: Ajustes,
    pub corte: Corte,
    pub locais: ParametrosLocais,
}

impl Parametros {
    /// Lê e confere tudo **antes** da GPU.
    ///
    /// 🚨 JSON torto ou máscara de versão mais nova é erro, e não revelação
    /// vazia: revelar sem o que a foto tem seria entregar outra foto, calado.
    pub(crate) fn ler(&self) -> Result<Lidos, ErroDaRevelacao> {
        Ok(Lidos {
            ajustes: ajustes_de_json(&self.ajustes)?,
            corte: self.enquadramento.corte(),
            locais: locais_de_json(self.locais.as_deref())?,
        })
    }
}

/// Os ajustes por nome. Vazio é o neutro.
fn ajustes_de_json(json: &str) -> Result<Ajustes, ErroDaRevelacao> {
    let json = json.trim();
    if json.is_empty() {
        return Ok(Ajustes::default());
    }
    let recusado = |motivo: String| ErroDaRevelacao::Parametros { motivo };
    // O `serde` de uma struct também aceita uma lista, por posição: um vetor de
    // outra versão entraria com cada número no campo do vizinho.
    if !json.starts_with('{') {
        return Err(recusado("os ajustes são um objeto por nome".into()));
    }
    let ajustes: Ajustes =
        serde_json::from_str(json).map_err(|e| recusado(format!("ajustes: {e}")))?;
    let valores = ajustes.como_vetor();
    if let Some(i) = valores.iter().position(|v| !v.is_finite()) {
        return Err(recusado(format!(
            "{} não é um número que caiba no motor",
            Ajustes::NOMES[i]
        )));
    }
    Ok(ajustes)
}

/// As máscaras e os retoques. `None` e texto vazio são "sem".
fn locais_de_json(json: Option<&str>) -> Result<ParametrosLocais, ErroDaRevelacao> {
    match json.map(str::trim).filter(|j| !j.is_empty()) {
        None => Ok(ParametrosLocais::default()),
        Some(j) => ParametrosLocais::de_json(j).map_err(|e| ErroDaRevelacao::Parametros {
            motivo: format!("máscaras e retoques: {e}"),
        }),
    }
}

/// Ver [`crate::ajustes_neutros`].
pub(crate) fn ajustes_neutros() -> String {
    serde_json::to_string(&Ajustes::default()).expect("os ajustes viram JSON")
}

/// Um tamanho em pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct Tamanho {
    /// A largura.
    pub largura: u32,
    /// A altura.
    pub altura: u32,
}

/// A geometria de um enquadramento — ver [`crate::medidas`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct Medidas {
    /// A foto de pé depois dos giros de 90°: é nesse espaço que o recorte mora.
    pub espaco: Tamanho,
    /// Canto esquerdo do recorte, em pixels do espaço.
    pub x: u32,
    /// Canto de cima do recorte, em pixels do espaço.
    pub y: u32,
    /// O tamanho do recorte, em pixels do espaço.
    pub recorte: Tamanho,
    /// O tamanho do arquivo que sai.
    pub saida: Tamanho,
}

/// Ver [`crate::medidas`].
pub(crate) fn medidas(enquadramento: &Enquadramento, largura: u32, altura: u32) -> Medidas {
    let corte = enquadramento.corte();
    let (lg, ag) = corte.dimensoes_giradas(largura, altura);
    let (x, y, w, h) = corte.retangulo(lg, ag);
    let (sl, sa) = corte.dimensoes_de_saida(largura, altura);
    Medidas {
        espaco: Tamanho {
            largura: lg,
            altura: ag,
        },
        x,
        y,
        recorte: Tamanho {
            largura: w,
            altura: h,
        },
        saida: Tamanho {
            largura: sl,
            altura: sa,
        },
    }
}

/// Uma foto aberta: os pixels RGBA de pé, em sRGB, dentro do lado pedido.
pub(crate) struct Foto {
    pub largura: u32,
    pub altura: u32,
    pub rgba: Vec<u8>,
}

impl Foto {
    /// A mesma foto com a metade do lado, pela média de cada quadrado de quatro
    /// pixels. Foto de um pixel de lado fica como está nesse lado.
    pub(crate) fn metade(&self) -> Foto {
        let (largura, altura) = ((self.largura / 2).max(1), (self.altura / 2).max(1));
        let linha = self.largura as usize * 4;
        let mut rgba = Vec::with_capacity(largura as usize * altura as usize * 4);
        for y in 0..altura as usize {
            let cima = y * 2;
            let baixo = (cima + 1).min(self.altura as usize - 1);
            for x in 0..largura as usize {
                let esquerda = x * 2;
                let direita = (esquerda + 1).min(self.largura as usize - 1);
                for canal in 0..4 {
                    let ler = |y: usize, x: usize| u16::from(self.rgba[y * linha + x * 4 + canal]);
                    let soma = ler(cima, esquerda)
                        + ler(cima, direita)
                        + ler(baixo, esquerda)
                        + ler(baixo, direita);
                    rgba.push(((soma + 2) / 4) as u8);
                }
            }
        }
        Foto {
            largura,
            altura,
            rgba,
        }
    }
}

/// Abre o arquivo de pé e em sRGB, reduzido para o maior lado caber em
/// `lado_maximo`. Foto menor não é ampliada.
pub(crate) fn abrir_foto(arquivo: &[u8], lado_maximo: u32) -> Result<Foto, ErroDaRevelacao> {
    let recusado = |motivo: String| ErroDaRevelacao::Arquivo { motivo };
    let mut imagem: DynamicImage =
        foto_codec::orientacao::decodificar_de_pe(arquivo).map_err(|e| recusado(e.to_string()))?;
    if imagem.width() == 0 || imagem.height() == 0 {
        return Err(recusado("imagem sem tamanho".into()));
    }
    let lado_maximo = lado_maximo.max(1);
    if imagem.width().max(imagem.height()) > lado_maximo {
        imagem = imagem.resize(
            lado_maximo,
            lado_maximo,
            image::imageops::FilterType::Triangle,
        );
    }
    Ok(Foto {
        largura: imagem.width(),
        altura: imagem.height(),
        rgba: imagem.into_rgba8().into_raw(),
    })
}

#[cfg(test)]
pub(crate) mod testes {
    use super::*;

    /// Um degradê com cor em todo canto, em JPEG.
    pub(crate) fn foto_de_teste(largura: u32, altura: u32) -> Vec<u8> {
        let imagem = DynamicImage::ImageRgb8(image::RgbImage::from_fn(largura, altura, |x, y| {
            image::Rgb([
                (x * 255 / largura.max(1)) as u8,
                (y * 255 / altura.max(1)) as u8,
                ((x + y) * 255 / (largura + altura).max(1)) as u8,
            ])
        }));
        foto_codec::codificar(&imagem, 95).unwrap()
    }

    fn com(ajustes: &str) -> Parametros {
        Parametros {
            ajustes: ajustes.into(),
            enquadramento: Enquadramento::default(),
            locais: None,
        }
    }

    #[test]
    fn sem_ajuste_nenhum_e_o_neutro() {
        for vazio in ["", "  \n", "{}"] {
            assert_eq!(com(vazio).ler().unwrap().ajustes, Ajustes::default());
        }
        assert_eq!(
            com(&ajustes_neutros()).ler().unwrap().ajustes,
            Ajustes::default()
        );
    }

    #[test]
    fn o_ajuste_entra_pelo_nome_e_o_resto_fica_neutro() {
        let lidos = com(r#"{"exposure": 0.5, "bw_ativo": 1}"#).ler().unwrap();
        assert_eq!(lidos.ajustes.exposure, 0.5);
        assert_eq!(lidos.ajustes.bw_ativo, 1.0);
        assert_eq!(lidos.ajustes.contrast, 1.0);
    }

    #[test]
    fn nome_que_o_motor_nao_conhece_nao_atrapalha() {
        let lidos = com(r#"{"exposure": 1, "corte_x": 0.2, "do_futuro": 9}"#)
            .ler()
            .unwrap();
        assert_eq!(lidos.ajustes.exposure, 1.0);
    }

    #[test]
    fn ajuste_torto_e_erro_e_nao_foto_neutra() {
        for torto in [
            "{",
            "nada",
            "[1, 2, 3]",
            r#"{"exposure": "muito"}"#,
            r#"{"exposure": null}"#,
            r#"{"exposure": 1e300}"#,
        ] {
            assert!(
                matches!(com(torto).ler(), Err(ErroDaRevelacao::Parametros { .. })),
                "{torto}"
            );
        }
    }

    #[test]
    fn mascara_que_nao_se_le_e_erro_e_nao_foto_sem_mascara() {
        for torto in ["{ isto não é json", r#"{"versao": 4000000000}"#] {
            let p = Parametros {
                locais: Some(torto.into()),
                ..com("")
            };
            assert!(matches!(p.ler(), Err(ErroDaRevelacao::Parametros { .. })));
        }
        let p = Parametros {
            locais: Some("  ".into()),
            ..com("")
        };
        assert_eq!(p.ler().unwrap().locais, ParametrosLocais::default());
    }

    #[test]
    fn o_enquadramento_fora_da_faixa_entra_corrigido() {
        let corte = Enquadramento {
            x: -3.0,
            largura: 9.0,
            giro_90: 5,
            angulo: 90.0,
            altura: f32::NAN,
            ..Default::default()
        }
        .corte();
        assert_eq!((corte.x(), corte.largura()), (0.0, 1.0));
        assert_eq!(corte.giro_90(), 1);
        assert_eq!(corte.angulo(), 45.0);
        assert_eq!(corte.altura(), 1.0);
        assert!(Enquadramento::default().corte().e_inteiro());
    }

    #[test]
    fn a_perspectiva_do_desktop_chega_ao_motor() {
        let guiada = PerspectivaGuiada {
            rx: 6.0,
            ry: 0.0,
            rz: 0.0,
            foco: f32::INFINITY,
            vertical: 0.0,
            horizontal: 0.0,
        };
        let corte = Enquadramento {
            perspectiva: Some(guiada),
            ..Default::default()
        }
        .corte();
        assert!(corte.tem_perspectiva());
    }

    #[test]
    fn as_medidas_sao_as_do_arquivo_que_sai() {
        let e = Enquadramento {
            giro_90: 1,
            x: 0.25,
            largura: 0.5,
            ..Default::default()
        };
        let m = medidas(&e, 6000, 4000);
        let t = |largura, altura| Tamanho { largura, altura };
        assert_eq!(m.espaco, t(4000, 6000));
        assert_eq!((m.x, m.y), (1000, 0));
        assert_eq!(m.recorte, t(2000, 6000));
        assert_eq!(m.saida, t(2000, 6000));
    }

    #[test]
    fn a_foto_abre_dentro_do_lado_pedido_e_nunca_maior() {
        let arquivo = foto_de_teste(120, 80);
        let f = abrir_foto(&arquivo, 60).unwrap();
        assert_eq!((f.largura, f.altura), (60, 40));
        assert_eq!(f.rgba.len(), 60 * 40 * 4);
        let f = abrir_foto(&arquivo, 5000).unwrap();
        assert_eq!((f.largura, f.altura), (120, 80));
        // Zero não é um lado: vira o menor que existe, e não pânico.
        assert_eq!(abrir_foto(&arquivo, 0).unwrap().largura, 1);
    }

    #[test]
    fn a_metade_e_a_media_e_aceita_foto_de_um_pixel() {
        let foto = Foto {
            largura: 3,
            altura: 2,
            rgba: [0u8, 10, 99, 20, 30, 99]
                .iter()
                .flat_map(|v| [*v, 0, 255, 255])
                .collect(),
        };
        let m = foto.metade();
        assert_eq!((m.largura, m.altura), (1, 1));
        assert_eq!(m.rgba, [15, 0, 255, 255]);
        let m = m.metade();
        assert_eq!((m.largura, m.altura, m.rgba.len()), (1, 1, 4));
    }

    #[test]
    fn arquivo_cortado_vazio_ou_de_outra_coisa_e_erro() {
        let inteiro = foto_de_teste(64, 64);
        for torto in [&b""[..], b"isto nao e uma foto", &inteiro[..40]] {
            assert!(matches!(
                abrir_foto(torto, 2048),
                Err(ErroDaRevelacao::Arquivo { .. })
            ));
        }
    }
}
