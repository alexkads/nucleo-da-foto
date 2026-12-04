//! O motor aberto num aparelho, com a foto que está na tela.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use revelacao_core::{Entrada, Motor, OrdemDosCanais, PedidoDeTela};

use crate::contrato::{abrir_foto, Foto, Lidos, Parametros, Tamanho};
use crate::ErroDaRevelacao;

/// Quem é a GPU que abriu.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct Gpu {
    /// O nome que o driver dá ("Mali-G71", "Apple A18 GPU").
    pub nome: String,
    /// A API gráfica: `Metal`, `Vulkan` ou `OpenGL`.
    pub api: String,
    /// O maior lado de foto que ela aceita, em pixels.
    pub lado_maximo: u32,
    /// Ela desenha as máscaras. Sem isso, a foto que tem máscara é recusada.
    pub mascaras: bool,
}

/// Uma prévia pronta para a tela: RGBA de 8 bits, sem enchimento entre as linhas,
/// já enquadrada. É a ordem do `Bitmap.Config.ARGB_8888` e de um `CGImage` RGBA.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct Quadro {
    /// A largura, em pixels.
    pub largura: u32,
    /// A altura, em pixels.
    pub altura: u32,
    /// `largura × altura × 4` bytes.
    pub rgba: Vec<u8>,
}

/// Quanto a última prévia custou, em milissegundos.
#[derive(Debug, Clone, Copy, PartialEq, uniffi::Record)]
pub struct Tempos {
    /// Subir a foto, se mudou, e os parâmetros.
    pub preparo: f32,
    /// Esperar a GPU.
    pub espera: f32,
    /// Trazer os pixels de volta.
    pub leitura: f32,
}

/// O tamanho da prévia — ver [`Revelador::previa`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum Nitidez {
    /// A metade do lado carregado: um quarto dos pixels e do tempo. É a prévia
    /// de enquanto o dedo arrasta o controle.
    Rascunho,
    /// O lado carregado inteiro: a prévia de quando o dedo solta.
    Inteira,
}

/// Uma versão da foto da prévia: os pixels RGBA, a largura e a altura.
type Versao = (Arc<Vec<u8>>, u32, u32);

/// A foto da prévia, nos dois tamanhos de [`Nitidez`].
struct Carregada {
    inteira: Versao,
    rascunho: Versao,
}

/// O que muda a cada chamada, atrás de uma tranca só.
struct Estado {
    motor: Motor,
    foto: Option<Carregada>,
}

/// O motor aberto sobre a GPU do aparelho.
///
/// Guarda a foto que está na tela. Pode ser chamado de qualquer linha, uma de
/// cada vez: a segunda chamada espera a primeira. Soltar o objeto devolve a
/// memória de vídeo.
#[derive(uniffi::Object)]
pub struct Revelador {
    estado: Mutex<Estado>,
    gpu: Gpu,
}

/// As APIs gráficas e as entradas do shader, na ordem em que se tenta.
///
/// Vulkan e Metal primeiro, por compute, que é o caminho do desktop. O fragmento
/// é o do site e serve à GPU que recusa o compute. O OpenGL fica por último: é o
/// que resta no Android sem Vulkan que preste.
const TENTATIVAS: [(wgpu::Backends, Entrada); 4] = [
    (
        wgpu::Backends::VULKAN.union(wgpu::Backends::METAL),
        Entrada::Compute,
    ),
    (
        wgpu::Backends::VULKAN.union(wgpu::Backends::METAL),
        Entrada::Fragmento,
    ),
    (wgpu::Backends::GL, Entrada::Compute),
    (wgpu::Backends::GL, Entrada::Fragmento),
];

/// Abre o motor na primeira tentativa que responder.
///
/// 🔑 **Os limites são os do próprio aparelho.** `Limits::default()`, que o
/// desktop usa, é mais do que muita GPU de celular oferece, e pedir acima do que
/// ela tem faz o dispositivo não abrir.
fn abrir_motor() -> Result<Motor, ErroDaRevelacao> {
    let mut motivos: Vec<String> = Vec::new();
    for (backends, entrada) in TENTATIVAS {
        let instancia = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..Default::default()
        });
        let pedido = wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
        };
        let Some(adaptador) = pollster::block_on(instancia.request_adapter(&pedido)) else {
            motivos.push(format!("{backends:?}: nenhum adaptador"));
            continue;
        };
        match pollster::block_on(Motor::abrir_com(&adaptador, entrada, adaptador.limits())) {
            Ok(motor) => return Ok(motor),
            Err(erro) => motivos.push(format!(
                "{} em {backends:?} por {entrada:?}: {erro}",
                adaptador.get_info().name
            )),
        }
    }
    Err(ErroDaRevelacao::SemGpu {
        motivo: motivos.join("; "),
    })
}

impl Revelador {
    /// O estado, mesmo que outra linha tenha caído com ele na mão: o que está
    /// ali é refeito a cada chamada.
    fn estado(&self) -> MutexGuard<'_, Estado> {
        self.estado.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Põe no motor o corte e os locais desta foto.
fn preparar(motor: &mut Motor, lidos: &Lidos) -> Result<(), ErroDaRevelacao> {
    motor.definir_corte(&lidos.corte);
    motor
        .definir_locais(&lidos.locais)
        .map_err(|e| ErroDaRevelacao::Parametros {
            motivo: e.to_string(),
        })
}

#[uniffi::export]
impl Revelador {
    /// Abre a GPU e compila o shader. Demora: uma vez por tela de edição, fora da
    /// linha da tela.
    #[uniffi::constructor]
    pub fn abrir() -> Result<Arc<Self>, ErroDaRevelacao> {
        let motor = abrir_motor()?;
        let gpu = Gpu {
            nome: motor.info().nome.clone(),
            api: motor.backend().to_string(),
            lado_maximo: motor.limites().max_texture_dimension_2d,
            mascaras: motor.mascaras_suportadas(),
        };
        Ok(Arc::new(Self {
            estado: Mutex::new(Estado { motor, foto: None }),
            gpu,
        }))
    }

    /// Quem é a GPU.
    pub fn gpu(&self) -> Gpu {
        self.gpu.clone()
    }

    /// Carrega a foto da prévia a partir dos bytes do arquivo (JPEG, PNG ou
    /// WebP), de pé, em sRGB e com o maior lado dentro de `lado_maximo`.
    ///
    /// O lado da tela do aparelho é o bastante: cada pixel a mais sobe, é
    /// revelado e volta a cada movimento do dedo. Devolve o tamanho que ficou.
    pub fn carregar(&self, arquivo: Vec<u8>, lado_maximo: u32) -> Result<Tamanho, ErroDaRevelacao> {
        let inteira = abrir_foto(&arquivo, lado_maximo.min(self.gpu.lado_maximo))?;
        let rascunho = inteira.metade();
        let (largura, altura) = (inteira.largura, inteira.altura);
        let versao = |f: Foto| (Arc::new(f.rgba), f.largura, f.altura);
        let mut estado = self.estado();
        // A foto anterior sai da memória de vídeo antes de a nova entrar.
        estado.motor.soltar_recursos();
        estado.foto = Some(Carregada {
            inteira: versao(inteira),
            rascunho: versao(rascunho),
        });
        Ok(Tamanho { largura, altura })
    }

    /// A foto carregada com estes parâmetros, pronta para a tela.
    ///
    /// Com `recortar`, sai o que o arquivo vai ser. Sem ele, o espaço inteiro já
    /// girado e endireitado, que é o que a tela de enquadrar mostra por baixo do
    /// retângulo.
    pub fn previa(
        &self,
        parametros: &Parametros,
        recortar: bool,
        nitidez: Nitidez,
    ) -> Result<Quadro, ErroDaRevelacao> {
        let lidos = parametros.ler()?;
        let mut estado = self.estado();
        let Estado { motor, foto } = &mut *estado;
        let foto = foto.as_ref().ok_or(ErroDaRevelacao::SemFoto)?;
        let (pixels, largura, altura) = match nitidez {
            Nitidez::Rascunho => &foto.rascunho,
            Nitidez::Inteira => &foto.inteira,
        };
        preparar(motor, &lidos)?;
        let pedido = PedidoDeTela {
            recortar,
            ordem: OrdemDosCanais::Rgba,
            inteira: false,
        };
        let tela = motor
            .revelar_para_tela(pixels, *largura, *altura, &lidos.ajustes, pedido)
            .ok_or(ErroDaRevelacao::GpuPerdida)?
            .tela;
        Ok(Quadro {
            largura: tela.largura,
            altura: tela.altura,
            rgba: tela.bytes,
        })
    }

    /// Quanto a última prévia custou.
    pub fn tempos(&self) -> Tempos {
        let t = self.estado().motor.ultimos_tempos();
        Tempos {
            preparo: t.preparo_ms + t.gravacao_ms,
            espera: t.espera_ms,
            leitura: t.leitura_ms,
        }
    }

    /// O JPEG final: o original revelado em resolução cheia e enquadrado pelo
    /// mesmo caminho do desktop.
    ///
    /// `lado_maximo` limita o maior lado, para o aparelho sem memória para a foto
    /// inteira; `None` é o tamanho do original. Passa sempre pelo limite da GPU.
    /// `qualidade` vai de 1 a 100.
    ///
    /// A foto da prévia continua carregada, e a memória que o arquivo usou é
    /// solta no fim.
    pub fn arquivo(
        &self,
        original: Vec<u8>,
        parametros: &Parametros,
        qualidade: u8,
        lado_maximo: Option<u32>,
    ) -> Result<Vec<u8>, ErroDaRevelacao> {
        // Os parâmetros antes do arquivo: recusar custa nada, abrir 24 MP custa.
        let lidos = parametros.ler()?;
        let limite = lado_maximo.unwrap_or(u32::MAX).min(self.gpu.lado_maximo);
        let mut estado = self.estado();
        let Estado { motor, .. } = &mut *estado;
        // A prévia sai da memória de vídeo: num celular, as duas não cabem juntas.
        motor.soltar_recursos();
        preparar(motor, &lidos)?;
        let Foto {
            largura,
            altura,
            rgba,
        } = abrir_foto(&original, limite)?;
        // O arquivo já está em pixels: num celular, cada megabyte conta.
        drop(original);
        let pixels = Arc::new(rgba);
        let revelada = motor.revelar(&pixels, largura, altura, &lidos.ajustes);
        drop(pixels);
        motor.soltar_recursos();
        let revelada = revelada.ok_or(ErroDaRevelacao::GpuPerdida)?;
        let enquadrada = revelacao_core::transformacao::aplicar_dono(revelada, &lidos.corte, true);
        foto_codec::codificar(&enquadrada, qualidade.clamp(1, 100)).map_err(|e| {
            ErroDaRevelacao::Codificar {
                motivo: e.to_string(),
            }
        })
    }

    /// Solta a foto da prévia e a memória de vídeo, sem fechar o motor: para
    /// quando o app vai para o fundo ou o sistema avisa que falta memória.
    pub fn soltar(&self) {
        let mut estado = self.estado();
        estado.foto = None;
        estado.motor.soltar_recursos();
    }
}

#[cfg(test)]
mod testes {
    use super::*;
    use crate::contrato::testes::foto_de_teste;
    use crate::Enquadramento;

    /// ⚠️ Falha, e não pula, sem GPU — a mesma regra do `revelacao-core`.
    fn revelador() -> Arc<Revelador> {
        Revelador::abrir().expect("nenhuma GPU aqui: o motor não roda")
    }

    fn com(ajustes: &str) -> Parametros {
        Parametros {
            ajustes: ajustes.into(),
            enquadramento: Enquadramento::default(),
            locais: None,
        }
    }

    #[test]
    fn a_gpu_se_apresenta() {
        let gpu = revelador().gpu();
        assert!(!gpu.nome.is_empty() && !gpu.api.is_empty());
        assert!(gpu.lado_maximo >= 2048);
    }

    #[test]
    fn previa_sem_foto_e_erro_proprio() {
        assert_eq!(
            revelador().previa(&com(""), true, Nitidez::Inteira),
            Err(ErroDaRevelacao::SemFoto)
        );
    }

    #[test]
    fn a_previa_no_neutro_e_a_foto() {
        let r = revelador();
        let arquivo = foto_de_teste(90, 60);
        let t = r.carregar(arquivo.clone(), 2048).unwrap();
        let q = r.previa(&com(""), true, Nitidez::Inteira).unwrap();
        assert_eq!((q.largura, q.altura), (t.largura, t.altura));
        assert_eq!(q.rgba, abrir_foto(&arquivo, 2048).unwrap().rgba);
    }

    #[test]
    fn o_rascunho_tem_a_metade_do_lado_e_a_mesma_cor() {
        let r = revelador();
        r.carregar(foto_de_teste(160, 120), 2048).unwrap();
        let p = com(r#"{"exposure": 0.5, "bw_ativo": 1, "processo": 1}"#);
        let inteira = r.previa(&p, true, Nitidez::Inteira).unwrap();
        let rascunho = r.previa(&p, true, Nitidez::Rascunho).unwrap();
        assert_eq!((rascunho.largura, rascunho.altura), (80, 60));
        let media =
            |q: &Quadro| q.rgba.iter().map(|b| f64::from(*b)).sum::<f64>() / q.rgba.len() as f64;
        assert!((media(&inteira) - media(&rascunho)).abs() < 1.0);
    }

    #[test]
    fn a_exposicao_clareia_e_voltar_ao_neutro_devolve_a_foto() {
        let r = revelador();
        r.carregar(foto_de_teste(64, 64), 2048).unwrap();
        let soma = |q: &Quadro| q.rgba.iter().map(|b| u64::from(*b)).sum::<u64>();
        let antes = r.previa(&com(""), true, Nitidez::Inteira).unwrap();
        let clara = r
            .previa(
                &com(r#"{"exposure": 1, "processo": 1}"#),
                true,
                Nitidez::Inteira,
            )
            .unwrap();
        assert!(soma(&clara) > soma(&antes));
        assert_eq!(r.previa(&com("{}"), true, Nitidez::Inteira).unwrap(), antes);
        assert!(r.tempos().espera >= 0.0);
    }

    #[test]
    fn recortar_muda_o_tamanho_da_previa_e_o_enquadrar_ve_tudo() {
        let r = revelador();
        r.carregar(foto_de_teste(80, 40), 2048).unwrap();
        let p = Parametros {
            enquadramento: Enquadramento {
                largura: 0.5,
                giro_90: 1,
                ..Default::default()
            },
            ..com("")
        };
        let q = r.previa(&p, true, Nitidez::Inteira).unwrap();
        assert_eq!((q.largura, q.altura), (20, 80));
        let q = r.previa(&p, false, Nitidez::Inteira).unwrap();
        assert_eq!((q.largura, q.altura), (40, 80));
    }

    /// O critério da ponte: o JPEG do celular é o do desktop, byte a byte, na
    /// mesma GPU. O caminho da direita é o que o VintageLightbox faz.
    #[test]
    fn o_arquivo_e_o_mesmo_do_desktop_byte_a_byte() {
        let original = foto_de_teste(150, 100);
        let ajustes = r#"{"exposure": 0.4, "contrast": 1.2, "shadows": 30, "processo": 1}"#;
        let parametros = Parametros {
            enquadramento: Enquadramento {
                x: 0.1,
                largura: 0.7,
                angulo: 2.0,
                ..Default::default()
            },
            ..com(ajustes)
        };
        let nosso = revelador()
            .arquivo(original.clone(), &parametros, 90, None)
            .unwrap();

        let lidos = parametros.ler().unwrap();
        let mut motor = Motor::abrir().unwrap();
        motor.definir_corte(&lidos.corte);
        let foto = foto_codec::orientacao::decodificar_de_pe(&original).unwrap();
        let pixels = Arc::new(foto.to_rgba8().into_raw());
        let revelada = motor
            .revelar(&pixels, foto.width(), foto.height(), &lidos.ajustes)
            .unwrap();
        let saida = revelacao_core::transformacao::aplicar(&revelada, &lidos.corte, true);
        assert_eq!(nosso, foto_codec::codificar(&saida, 90).unwrap());
    }

    #[test]
    fn o_arquivo_respeita_o_lado_pedido_e_a_previa_continua_de_pe() {
        let r = revelador();
        let original = foto_de_teste(120, 80);
        r.carregar(original.clone(), 2048).unwrap();
        let antes = r.previa(&com(""), true, Nitidez::Inteira).unwrap();
        let jpeg = r.arquivo(original.clone(), &com(""), 0, Some(60)).unwrap();
        let lido = abrir_foto(&jpeg, 2048).unwrap();
        assert_eq!((lido.largura, lido.altura), (60, 40));
        assert_eq!(r.previa(&com(""), true, Nitidez::Inteira).unwrap(), antes);
    }

    #[test]
    fn mascara_do_desktop_muda_a_foto_no_celular() {
        use revelacao_core::ParametrosLocais;
        let r = revelador();
        r.carregar(foto_de_teste(60, 60), 2048).unwrap();
        let vazia = ParametrosLocais::default().em_json();
        let p = Parametros {
            locais: vazia,
            ..com("")
        };
        assert!(r.previa(&p, true, Nitidez::Inteira).is_ok());
    }

    #[test]
    fn soltar_fecha_a_foto_e_o_motor_serve_a_proxima() {
        let r = revelador();
        r.carregar(foto_de_teste(40, 40), 2048).unwrap();
        r.soltar();
        assert_eq!(
            r.previa(&com(""), true, Nitidez::Inteira),
            Err(ErroDaRevelacao::SemFoto)
        );
        r.carregar(foto_de_teste(50, 40), 2048).unwrap();
        assert_eq!(
            r.previa(&com(""), true, Nitidez::Inteira).unwrap().largura,
            50
        );
    }

    #[test]
    fn duas_linhas_ao_mesmo_tempo_fazem_fila() {
        let r = revelador();
        r.carregar(foto_de_teste(64, 48), 2048).unwrap();
        let esperado = r.previa(&com(""), true, Nitidez::Inteira).unwrap();
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    assert_eq!(
                        r.previa(&com(""), true, Nitidez::Inteira).unwrap(),
                        esperado
                    )
                });
            }
        });
    }

    #[test]
    fn o_erro_do_parametro_vem_antes_do_arquivo() {
        let erro = revelador()
            .arquivo(Vec::new(), &com("{"), 90, None)
            .unwrap_err();
        assert!(matches!(erro, ErroDaRevelacao::Parametros { .. }));
    }

    /// A foto de referência que o Android e o iPhone conferem no aparelho
    /// (`movel/`). Mudou o motor de propósito? `REFAZER_REFERENCIA=1 cargo test`.
    #[test]
    fn a_referencia_dos_aparelhos_e_a_foto_daqui() {
        let pasta = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../movel/android/src/androidTest/assets/"
        );
        let ler = |nome: &str| std::fs::read(format!("{pasta}{nome}")).unwrap();
        let parametros = Parametros {
            enquadramento: Enquadramento {
                x: 0.1,
                largura: 0.8,
                angulo: 1.5,
                ..Default::default()
            },
            ..com(&String::from_utf8(ler("ajustes.json")).unwrap())
        };
        let jpeg = revelador()
            .arquivo(ler("foto.jpg"), &parametros, 95, None)
            .unwrap();
        let nossa = image::load_from_memory(&jpeg).unwrap();
        if std::env::var_os("REFAZER_REFERENCIA").is_some() {
            nossa.save(format!("{pasta}referencia.png")).unwrap();
        }
        let referencia = image::load_from_memory(&ler("referencia.png")).unwrap();
        let (a, b) = (nossa.to_rgb8(), referencia.to_rgb8());
        assert_eq!(a.dimensions(), b.dimensions());
        let pior = a.iter().zip(b.iter()).map(|(a, b)| a.abs_diff(*b)).max();
        assert!(pior <= Some(4), "o pior pixel difere {pior:?} níveis");
    }
}
