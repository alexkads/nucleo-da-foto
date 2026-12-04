//! O motor de revelação: wgpu, o WGSL, e a passada que aplica os 46 ajustes.
//!
//! 🔑 **Ele mora aqui, e não no crate de interface, porque wgpu é detalhe
//! técnico.** Estava em `ui-gpui/revelacao/processador.rs` por herança: veio do
//! `gpu_processor.rs` do `crates/ui`, onde nasceu colado na tela. O que o
//! descolou foi a exportação: `ImageExporterImpl` tinha a **própria**
//! implementação dos ajustes, na CPU, com 15 dos 46 e uma matemática que já
//! divergia. Com o motor num lugar só, a tela e o arquivo atravessam o
//! **mesmo** `.wgsl` — e desde 2026-09-04 o navegador também.
//!
//! ## As duas entradas
//!
//! O corpo (`shaders/corpo.wgsl`) é um; o ponto de entrada são dois:
//!
//! | [`Entrada`] | quem usa | por quê |
//! |---|---|---|
//! | `Compute` | desktop (Metal, Vulkan, DX12) | um invocation por pixel, storage texture |
//! | `Fragmento` | navegador (WebGPU **e** WebGL2) | o WebGL2 não tem compute nem storage texture |
//!
//! A concatenação é feita em tempo de compilação do Rust (`concat!` +
//! `include_str!`), então não há como as duas entradas verem corpos diferentes.
//! Quem prende que revelam o mesmo pixel é
//! `o_fragmento_revela_o_mesmo_pixel_que_o_compute`.
//!
//! ## Síncrono no desktop, assíncrono no navegador
//!
//! `request_device` e a leitura de volta (`map_async`) são assíncronos no wgpu.
//! O desktop bloqueia a thread de fundo com `pollster` ([`Motor::abrir`],
//! [`Motor::revelar`]); o navegador não tem thread para bloquear, e usa
//! [`Motor::abrir_com`] e [`Motor::revelar_async`]. É a mesma função por baixo.
//!
//! ## O que ficou do outro lado
//!
//! A fila de pedidos — thread, canal, descarte do pedido velho durante um
//! arrasto — continua em `ui-gpui`: é resposta a um dedo arrastando um slider,
//! e não tem o que fazer numa exportação, que roda uma vez e espera.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use image::DynamicImage;
use lru::LruCache;

use crate::ajustes::{Ajustes, TAMANHO_DO_UNIFORM};
use crate::enquadrador::{ImagemDaTela, PedidoDeTela, RevelacaoParaTela};
use crate::locais::ParametrosLocais;
use crate::mascaras::{Mascaras, MedidasDosLocais, Rasterizador};
use crate::transformacao::{Corte, Quadro};

/// O shader do desktop: o corpo mais a entrada por compute.
const SHADER_COMPUTE: &str = concat!(
    include_str!("shaders/corpo.wgsl"),
    include_str!("shaders/entrada_compute.wgsl")
);

/// O shader do navegador: o corpo mais a entrada por vértice e fragmento.
const SHADER_FRAGMENTO: &str = concat!(
    include_str!("shaders/corpo.wgsl"),
    include_str!("shaders/entrada_fragmento.wgsl")
);

/// O formato em que a revelação é lida de volta — o mesmo da textura de entrada.
const FORMATO_DE_LEITURA: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// Por onde o shader entra: ver o módulo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entrada {
    /// `@compute` escrevendo numa storage texture. O desktop.
    Compute,
    /// `@vertex` + `@fragment` escrevendo no alvo do render pass. O navegador.
    Fragmento,
}

/// O pipeline de cada entrada.
///
/// O de fragmento é **um por formato de alvo**: a textura de leitura é
/// `Rgba8Unorm`, e a superfície de um canvas é o que o navegador preferir
/// (`Bgra8Unorm` no WebGPU). O render pipeline grava o formato do alvo, então
/// há um para cada, criados quando pedidos e guardados.
enum Pipeline {
    Compute(wgpu::ComputePipeline),
    Fragmento {
        modulo: wgpu::ShaderModule,
        layout_do_grupo: wgpu::BindGroupLayout,
        layout: wgpu::PipelineLayout,
        por_formato: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    },
}

/// Recursos por tamanho de imagem.
///
/// Trocar de foto no mesmo tamanho reaproveita textura e buffer; trocar de
/// tamanho cria de novo. O cache guarda cinco tamanhos porque uma sessão de
/// revelação alterna entre poucas resoluções (o preview, o full, o recorte), e
/// recriar textura a cada troca aparece como engasgo.
struct Recursos {
    textura_entrada: wgpu::Texture,
    textura_saida: wgpu::Texture,
    buffer_ajustes: wgpu::Buffer,
    buffer_saida: wgpu::Buffer,
    grupo: wgpu::BindGroup,
    bytes_por_linha_alinhado: u32,
    bytes_por_linha: u32,
    /// Os pixels que já estão na textura de entrada — por identidade de `Arc`,
    /// não por conteúdo. Comparar 24 MB byte a byte para decidir se vale subir
    /// 24 MB custaria quase o mesmo que subir.
    ultimos_pixels: Option<Arc<Vec<u8>>>,
    /// O quadro do arquivo que sai (`QuadroDeSaida` no WGSL) — ver
    /// [`Motor::definir_corte`].
    buffer_quadro: wgpu::Buffer,
    /// A última preparação subiu os pixels para a GPU (foto nova ou tamanho
    /// novo) — o que separa "trocar de foto" de "mexer num slider" no custo.
    subiu_agora: bool,
    /// A guia da Claridade, da Textura e do Remover névoa (`guia.rs`), de 1×1
    /// enquanto nenhum dos três está em uso.
    textura_guia: wgpu::Texture,
    /// A luz do céu e se há guia (`DadosDaGuia` no WGSL).
    buffer_guia: wgpu::Buffer,
    /// Os pixels de que a guia em uso saiu — por identidade de `Arc`, como
    /// `ultimos_pixels`.
    pixels_da_guia: Option<Arc<Vec<u8>>>,
    /// As máscaras locais deste tamanho — cache refeito da revelação.
    mascaras: Mascaras,
    /// Clone e Heal deste tamanho — o resultado que a revelação lê.
    retoques: crate::retoque::Retoques,
    /// As tabelas medidas no Lightroom (`lightroom.rs`), que o processo 1 lê.
    /// Fixas: sobem uma vez, na criação.
    textura_tabelas: wgpu::Texture,
}

/// A textura que a revelação lê: a entrada original, ou o último retoque.
fn entrada_efetiva(recursos: &Recursos) -> &wgpu::Texture {
    recursos
        .retoques
        .resultado()
        .unwrap_or(&recursos.textura_entrada)
}

fn criar_recursos(
    dispositivo: &wgpu::Device,
    fila: &wgpu::Queue,
    pipeline: &Pipeline,
    largura: u32,
    altura: u32,
) -> Recursos {
    /// Exigência do wgpu ao copiar textura para buffer.
    const ALINHAMENTO: u32 = 256;
    let bytes_por_linha = 4 * largura;
    let bytes_por_linha_alinhado = bytes_por_linha.div_ceil(ALINHAMENTO) * ALINHAMENTO;

    let descritor = |rotulo, uso| wgpu::TextureDescriptor {
        label: Some(rotulo),
        size: wgpu::Extent3d {
            width: largura,
            height: altura,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMATO_DE_LEITURA,
        usage: uso,
        view_formats: &[],
    };

    let textura_entrada = dispositivo.create_texture(&descritor(
        "Input Texture",
        wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
    ));
    // A saída é escrita pelo shader como storage (compute) ou como alvo de
    // render pass (fragmento) — e lida de volta por cópia nos dois casos.
    let uso_da_saida = match pipeline {
        Pipeline::Compute(_) => wgpu::TextureUsages::STORAGE_BINDING,
        Pipeline::Fragmento { .. } => wgpu::TextureUsages::RENDER_ATTACHMENT,
    };
    // `TEXTURE_BINDING`: a passada do enquadramento (`enquadrador.rs`) lê a
    // revelada com filtro bilinear para a tela.
    let textura_saida = dispositivo.create_texture(&descritor(
        "Output Texture",
        uso_da_saida | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::TEXTURE_BINDING,
    ));

    let buffer_ajustes = dispositivo.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Params Buffer"),
        size: TAMANHO_DO_UNIFORM,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });

    // Três linhas `vec4` (a terceira é a projetiva da perspectiva guiada):
    // 48 bytes, múltiplo de 16 como o WebGL2 exige.
    let buffer_quadro = dispositivo.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Quadro de saída"),
        size: 48,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let textura_guia = textura_da_guia(dispositivo, None, None);
    let buffer_guia = dispositivo.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Dados da guia"),
        size: 16,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mascaras = Mascaras::nova(dispositivo);
    let textura_tabelas = textura_das_tabelas(dispositivo, fila);
    let grupo = montar_grupo(
        dispositivo,
        pipeline,
        &textura_entrada,
        &textura_saida,
        &buffer_ajustes,
        &buffer_quadro,
        &mascaras,
        &textura_guia,
        &buffer_guia,
        &textura_tabelas,
    );

    let buffer_saida = dispositivo.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Output Buffer"),
        size: (bytes_por_linha_alinhado * altura) as wgpu::BufferAddress,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    Recursos {
        textura_entrada,
        textura_saida,
        buffer_ajustes,
        buffer_saida,
        grupo,
        bytes_por_linha_alinhado,
        bytes_por_linha,
        ultimos_pixels: None,
        buffer_quadro,
        subiu_agora: false,
        textura_guia,
        buffer_guia,
        pixels_da_guia: None,
        mascaras,
        retoques: Default::default(),
        textura_tabelas,
    }
}

/// As tabelas medidas no Lightroom (`lightroom.rs`) como textura `R32Float` —
/// lidas com `textureLoad`, sem filtro, então o WebGL2 não precisa de
/// filtro de ponto flutuante.
fn textura_das_tabelas(dispositivo: &wgpu::Device, fila: &wgpu::Queue) -> wgpu::Texture {
    use crate::lightroom::{tabelas, ALTURA, LARGURA};
    let tamanho = wgpu::Extent3d {
        width: LARGURA,
        height: ALTURA,
        depth_or_array_layers: 1,
    };
    let textura = dispositivo.create_texture(&wgpu::TextureDescriptor {
        label: Some("Tabelas do Lightroom"),
        size: tamanho,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R32Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    fila.write_texture(
        wgpu::ImageCopyTexture {
            texture: &textura,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        bytemuck::cast_slice(&tabelas()),
        wgpu::ImageDataLayout {
            offset: 0,
            bytes_per_row: Some(4 * LARGURA),
            rows_per_image: Some(ALTURA),
        },
        tamanho,
    );
    textura
}

/// O layout do grupo 0: entrada, saída (só no compute), ajustes, o quadro, as
/// máscaras, a guia e as tabelas do Lightroom. As ligações 3, 4 e 5 eram as
/// grades bilaterais do estágio darktable, que saiu em 2/out/2026.
///
/// Todas as texturas lidas são `Float { filterable: false }`: o shader só usa
/// `textureLoad`, e o `R32Float` das tabelas não é filtrável sem feature extra.
fn criar_layout_do_grupo(
    dispositivo: &wgpu::Device,
    estagio: wgpu::ShaderStages,
) -> wgpu::BindGroupLayout {
    let textura = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: estagio,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    let uniforme = |binding| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: estagio,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    };
    let mut entradas = vec![
        textura(0),
        uniforme(2),
        uniforme(6),
        // As máscaras locais: uma camada `R8Unorm` por máscara, e os ajustes delas.
        wgpu::BindGroupLayoutEntry {
            binding: 7,
            visibility: estagio,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2Array,
                multisampled: false,
            },
            count: None,
        },
        uniforme(8),
        // A guia da Claridade, da Textura e do Remover névoa, e os dados dela.
        textura(9),
        uniforme(10),
        // As tabelas medidas no Lightroom, do processo 1.
        textura(11),
    ];
    if estagio == wgpu::ShaderStages::COMPUTE {
        entradas.push(wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: estagio,
            ty: wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format: wgpu::TextureFormat::Rgba8Unorm,
                view_dimension: wgpu::TextureViewDimension::D2,
            },
            count: None,
        });
    }
    dispositivo.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("Layout do grupo 0"),
        entries: &entradas,
    })
}

/// O bind group do passe: entrada, saída (só no compute), ajustes, quadro,
/// máscaras, guia e tabelas. É refeito quando uma dessas texturas é recriada
/// (a guia de outra foto), e não a cada quadro.
#[allow(clippy::too_many_arguments)]
fn montar_grupo(
    dispositivo: &wgpu::Device,
    pipeline: &Pipeline,
    entrada: &wgpu::Texture,
    saida: &wgpu::Texture,
    ajustes: &wgpu::Buffer,
    quadro: &wgpu::Buffer,
    mascaras: &Mascaras,
    guia: &wgpu::Texture,
    dados_da_guia: &wgpu::Buffer,
    tabelas: &wgpu::Texture,
) -> wgpu::BindGroup {
    let vista = |t: &wgpu::Texture| t.create_view(&wgpu::TextureViewDescriptor::default());
    let v_mascaras = mascaras.vista();
    let v_guia = vista(guia);
    let v_tabelas = vista(tabelas);
    let (v_entrada, v_saida) = (vista(entrada), vista(saida));
    let mut entradas = vec![
        wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::TextureView(&v_entrada),
        },
        wgpu::BindGroupEntry {
            binding: 2,
            resource: ajustes.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 6,
            resource: quadro.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 7,
            resource: wgpu::BindingResource::TextureView(&v_mascaras),
        },
        wgpu::BindGroupEntry {
            binding: 8,
            resource: mascaras.buffer_params.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 9,
            resource: wgpu::BindingResource::TextureView(&v_guia),
        },
        wgpu::BindGroupEntry {
            binding: 10,
            resource: dados_da_guia.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 11,
            resource: wgpu::BindingResource::TextureView(&v_tabelas),
        },
    ];
    match pipeline {
        Pipeline::Compute(pipeline) => {
            entradas.push(wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&v_saida),
            });
            dispositivo.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Compute Bind Group"),
                layout: &pipeline.get_bind_group_layout(0),
                entries: &entradas,
            })
        }
        // O fragmento não tem o binding 1: a saída é o alvo do passe.
        Pipeline::Fragmento {
            layout_do_grupo, ..
        } => dispositivo.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Fragment Bind Group"),
            layout: layout_do_grupo,
            entries: &entradas,
        }),
    }
}

/// A guia (`guia.rs`) como textura `Rgba32Float`; sem guia, um texel neutro.
///
/// `Rgba32Float` porque o shader só usa `textureLoad` (o filtro bilinear é
/// feito à mão, como em `amostrar`), e assim o WebGL2 não precisa da extensão
/// de filtro de ponto flutuante.
fn textura_da_guia(
    dispositivo: &wgpu::Device,
    fila: Option<&wgpu::Queue>,
    guia: Option<&crate::guia::Guia>,
) -> wgpu::Texture {
    let (largura, altura) = guia.map_or((1, 1), |g| (g.largura, g.altura));
    let tamanho = wgpu::Extent3d {
        width: largura,
        height: altura,
        depth_or_array_layers: 1,
    };
    let textura = dispositivo.create_texture(&wgpu::TextureDescriptor {
        label: Some("Guia"),
        size: tamanho,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba32Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    if let (Some(fila), Some(guia)) = (fila, guia) {
        fila.write_texture(
            wgpu::ImageCopyTexture {
                texture: &textura,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            bytemuck::cast_slice(&guia.texels),
            wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(16 * largura),
                rows_per_image: Some(altura),
            },
            tamanho,
        );
    }
    textura
}

/// Por que o motor não abriu num adaptador que respondeu.
#[derive(Debug)]
pub enum ErroAoAbrir {
    /// O `request_device` recusou — limites, recursos, driver.
    Dispositivo(wgpu::RequestDeviceError),
    /// O dispositivo abriu, mas o shader ou o pipeline não compilou nele.
    Shader(String),
}

impl std::fmt::Display for ErroAoAbrir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dispositivo(erro) => write!(f, "{erro}"),
            Self::Shader(erro) => write!(f, "o shader não compilou: {erro}"),
        }
    }
}

impl std::error::Error for ErroAoAbrir {}

/// Uma tentativa de abrir o motor: quais APIs, e qual placa preferir.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tentativa {
    /// As APIs gráficas que a instância do wgpu pode usar nesta tentativa —
    /// uma só (DX12, Vulkan, a forçada por `VLB_GPU`) ou `Backends::all()`.
    pub backends: wgpu::Backends,
    /// Qual placa pedir ao `request_adapter`: `None` no Windows (a primeira
    /// listada, a da janela), `HighPerformance` nos outros.
    pub preferencia: wgpu::PowerPreference,
}

/// Em que ordem [`Motor::abrir`] tenta as APIs gráficas.
///
/// # 🪟 No Windows, DirectX 12 na placa da janela
///
/// No Mac a janela e o motor falam Metal; no Linux, os dois falam Vulkan. No
/// Windows o GPUI desenha em **DirectX 11**, e com `Backends::all()` o wgpu
/// pegava o **Vulkan** — duas famílias de driver na mesma máquina, e a
/// Revelação e a tela do cliente lentas só lá, com o Lightroom liso no mesmo
/// computador (dono, 27/set/2026). O Lightroom revela em DirectX 12.
///
/// 🔑 **E a placa é a primeira que o Windows lista, e não a "de alto
/// desempenho".** É a que o GPUI usa (`EnumAdapters(0)`, em
/// `gpui-pre-windows/directx_devices.rs`). Com `HighPerformance`, num notebook
/// com Intel e NVIDIA a janela ficava numa placa e a revelação na outra. Quem
/// muda a placa das duas juntas é o Windows: Configurações → Tela → Elementos
/// gráficos → "Alto desempenho" para o app.
///
/// O Vulkan continua logo atrás, se o DirectX 12 não abrir ou recusar o shader.
///
/// # 🔧 `VLB_GPU`
///
/// `dx12`, `vulkan`, `metal` ou `gl` força uma API só, para comparar as duas
/// na mesma máquina sem recompilar. Valor desconhecido é ignorado.
pub fn plano_de_abertura(no_windows: bool, pedido: Option<&str>) -> Vec<Tentativa> {
    let preferencia = if no_windows {
        wgpu::PowerPreference::None
    } else {
        wgpu::PowerPreference::HighPerformance
    };
    let pedido = pedido.map(|valor| valor.trim().to_ascii_lowercase());
    let forcado = match pedido.as_deref() {
        Some("dx12" | "d3d12" | "directx12") => Some(wgpu::Backends::DX12),
        Some("vulkan" | "vk") => Some(wgpu::Backends::VULKAN),
        Some("metal") => Some(wgpu::Backends::METAL),
        Some("gl" | "opengl") => Some(wgpu::Backends::GL),
        _ => None,
    };
    if let Some(backends) = forcado {
        return vec![Tentativa {
            backends,
            preferencia,
        }];
    }
    let mut plano = Vec::new();
    if no_windows {
        for backends in [wgpu::Backends::DX12, wgpu::Backends::VULKAN] {
            plano.push(Tentativa {
                backends,
                preferencia,
            });
        }
    }
    plano.push(Tentativa {
        backends: wgpu::Backends::all(),
        preferencia,
    });
    plano
}

/// O dispositivo, o pipeline e o cache de recursos — abertos uma vez.
///
/// ⚠️ **Abrir custa**: `request_adapter` e `request_device` são assíncronos e
/// levam dezenas de milissegundos. Quem revela abre um na thread de fundo e o
/// mantém pela sessão inteira; quem exporta abre um por lote, não por foto.
pub struct Motor {
    dispositivo: wgpu::Device,
    fila: wgpu::Queue,
    pipeline: Pipeline,
    /// Recursos por tamanho de imagem — ver [`Recursos`].
    cache: LruCache<(u32, u32), Recursos>,
    /// Qual API gráfica respondeu — Metal, Vulkan, WebGPU, WebGL2.
    ///
    /// 🔑 **É o selo que o editor do site mostra ao lado do nome do arquivo.**
    /// Lá ele separa WebGPU de WebGL2, que rendem diferente; aqui ele responde
    /// "a GPU está mesmo sendo usada, e por qual caminho" — a pergunta que
    /// aparece toda vez que alguém acha o arrasto lento.
    backend: &'static str,
    /// O enquadramento da foto que vai ser revelada — ver [`Motor::definir_corte`].
    corte: Corte,
    /// A revelação local da foto que vai ser revelada — ver [`Motor::definir_locais`].
    locais: ParametrosLocais,
    /// O adaptador desenha máscara (`R8Unorm` com blend) — ver `mascaras::suportado`.
    mascaras_suportadas: bool,
    /// Os pipelines das máscaras, criados na primeira revelação que tem uma.
    rasterizador: Option<Rasterizador>,
    /// Ver [`Motor::medidas_dos_locais`].
    medidas: MedidasDosLocais,
    /// O cronômetro da GPU — `None` quando o adaptador não carimba passadas
    /// (ver `crate::cronometro`).
    cronometro: Option<crate::cronometro::Cronometro>,
    /// A ferramenta de desempenho está gravando: carimbar as passadas.
    medir: bool,
    /// Ver [`Motor::ultimos_tempos`].
    tempos: TemposDoMotor,
    /// Ver [`Motor::info`].
    info: InfoDoAdaptador,
    /// O enquadramento na GPU (`enquadrador.rs`), criado na primeira
    /// revelação para a tela.
    enquadrador: Option<crate::enquadrador::Enquadrador>,
}

/// Quem é a GPU do motor — para o relatório de desempenho.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InfoDoAdaptador {
    /// O nome da placa, como o driver o dá ("Apple M2", "NVIDIA GeForce …").
    pub nome: String,
    /// A API gráfica, por extenso: `Metal`, `Vulkan`, `DirectX 12`, `OpenGL`,
    /// `WebGPU` ou `sem GPU`.
    pub backend: &'static str,
    /// `integrada`, `dedicada`, `virtual`, `cpu` ou `outra`.
    pub tipo: &'static str,
    /// O nome do driver e a versão, quando o backend diz (Vulkan e DX12
    /// costumam dizer; Metal não).
    pub driver: String,
    /// O complemento do driver (em geral a versão), quando o backend diz;
    /// vazio senão.
    pub driver_info: String,
    /// Os ids PCI do fabricante e da placa (0 quando o backend não diz).
    ///
    /// Este é o do fabricante (`0x10de` NVIDIA, `0x1002` AMD, `0x8086` Intel…).
    pub fabricante_id: u32,
    /// O id PCI da placa, dentro do fabricante (0 quando o backend não diz).
    pub placa_id: u32,
    /// O motor mede o tempo de GPU por timestamp query (no adaptador que o
    /// motor abriu); nos da lista, se o adaptador oferece.
    pub carimbos: bool,
}

impl InfoDoAdaptador {
    fn de(dados: &wgpu::AdapterInfo, carimbos: bool) -> Self {
        Self {
            nome: dados.name.clone(),
            backend: nome_do_backend(dados.backend),
            tipo: match dados.device_type {
                wgpu::DeviceType::IntegratedGpu => "integrada",
                wgpu::DeviceType::DiscreteGpu => "dedicada",
                wgpu::DeviceType::VirtualGpu => "virtual",
                wgpu::DeviceType::Cpu => "cpu",
                wgpu::DeviceType::Other => "outra",
            },
            driver: dados.driver.clone(),
            driver_info: dados.driver_info.clone(),
            fabricante_id: dados.vendor,
            placa_id: dados.device,
            carimbos,
        }
    }
}

fn nome_do_backend(backend: wgpu::Backend) -> &'static str {
    match backend {
        wgpu::Backend::Metal => "Metal",
        wgpu::Backend::Vulkan => "Vulkan",
        wgpu::Backend::Dx12 => "DirectX 12",
        wgpu::Backend::Gl => "OpenGL",
        wgpu::Backend::BrowserWebGpu => "WebGPU",
        wgpu::Backend::Empty => "sem GPU",
    }
}

/// Todas as GPUs que o wgpu enxerga nesta máquina, por todos os backends.
///
/// 🔑 É o que separa "a máquina é fraca" de "o motor abriu na placa errada": um
/// notebook com placa dedicada e o motor na integrada, ou no OpenGL com o
/// Vulkan disponível. ⚠️ Custa dezenas a centenas de milissegundos (abre cada
/// backend): chamar numa thread de fundo, uma vez.
#[cfg(not(target_arch = "wasm32"))]
pub fn adaptadores_da_maquina() -> Vec<InfoDoAdaptador> {
    let instancia = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::all(),
        ..Default::default()
    });
    instancia
        .enumerate_adapters(wgpu::Backends::all())
        .iter()
        .map(|a| InfoDoAdaptador::de(&a.get_info(), crate::cronometro::suportado(a)))
        .collect()
}

/// O que a última revelação custou, por etapa.
///
/// 🚨 **As etapas de CPU não são tempo de shader.** `espera_ms` é do `submit`
/// até a foto voltar mapeada: GPU trabalhando, fila, driver e a cópia — é a
/// espera que a thread do motor sente. Quanto os shaders levaram é `gpu`, que
/// só existe com timestamp query.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TemposDoMotor {
    /// CPU: recursos, subida da textura (se a foto mudou), a guia e os uniformes.
    pub preparo_ms: f32,
    /// CPU: gravar o encoder (máscaras, retoques, a passada) e o `submit`.
    pub gravacao_ms: f32,
    /// Do `submit` até o buffer da foto voltar — espera por GPU.
    pub espera_ms: f32,
    /// CPU: copiar as linhas alinhadas da GPU para a imagem.
    pub leitura_ms: f32,
    /// A foto subiu para a GPU nesta revelação.
    pub subiu_textura: bool,
    /// Os tempos medidos na GPU — `None` sem suporte ou sem medição ligada.
    pub gpu: Option<crate::cronometro::TemposDaGpu>,
}

/// Por que o motor recusou uma revelação local.
#[derive(Debug, Clone, PartialEq)]
pub enum ErroDeMascara {
    /// O adaptador não desenha em `R8Unorm` com blend. Revelar sem as máscaras
    /// seria entregar outra foto calado — quem chama decide (a exportação falha).
    SemSuporte,
}

impl std::fmt::Display for ErroDeMascara {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ErroDeMascara::SemSuporte => write!(
                f,
                "esta GPU não desenha máscara (R8Unorm como alvo com blend)"
            ),
        }
    }
}

impl std::error::Error for ErroDeMascara {}

impl Motor {
    /// `None` quando não há adaptador de GPU.
    ///
    /// 🚨 **E aí não há caminho de CPU para cair.** O `crates/ui` tinha um —
    /// uma segunda implementação da mesma matemática, com resultado diferente
    /// do shader — e ele não veio junto de propósito: um motor que responde
    /// "certo por outro caminho" é pior que um que responde "não sei".
    ///
    /// Quem chama decide o que fazer com o `None`: a Revelação mostra a foto sem
    /// ajuste, e a exportação **falha**, porque gravar arquivo com os ajustes
    /// descartados em silêncio é o defeito que ela acabou de deixar de ter.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn abrir() -> Option<Self> {
        Self::abrir_por(Entrada::Compute)
    }

    /// [`Motor::abrir`] com a entrada escolhida — o desktop usa `Compute`; o
    /// `Fragmento` em nativo existe para o teste que compara os dois.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn abrir_por(entrada: Entrada) -> Option<Self> {
        let pedido = std::env::var("VLB_GPU").ok();
        for tentativa in plano_de_abertura(cfg!(target_os = "windows"), pedido.as_deref()) {
            let instancia = wgpu::Instance::new(wgpu::InstanceDescriptor {
                backends: tentativa.backends,
                ..Default::default()
            });
            let Some(adaptador) =
                pollster::block_on(instancia.request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: tentativa.preferencia,
                    compatible_surface: None,
                    force_fallback_adapter: false,
                }))
            else {
                continue;
            };
            match pollster::block_on(Self::abrir_com(
                &adaptador,
                entrada,
                wgpu::Limits::default(),
            )) {
                Ok(motor) => return Some(motor),
                // O próximo da lista: um backend que abriu e não compilou o
                // shader não pode deixar a Revelação sem motor.
                Err(erro) => eprintln!(
                    "[motor] {:?} em {} não abriu: {erro}",
                    tentativa.backends,
                    adaptador.get_info().name
                ),
            }
        }
        None
    }

    /// Abre o dispositivo num adaptador que quem chama já escolheu.
    ///
    /// É a porta do navegador: lá o adaptador tem de ser compatível com a
    /// superfície do canvas, e os limites dependem do backend que respondeu
    /// (`Limits::downlevel_webgl2_defaults()` no WebGL2, com a resolução do
    /// adaptador por cima — o padrão sozinho declara 2048 px de textura).
    ///
    /// Devolve o erro do wgpu, e não `None`: no navegador a mensagem é a
    /// única pista de por que um adaptador que respondeu não abriu.
    pub async fn abrir_com(
        adaptador: &wgpu::Adapter,
        entrada: Entrada,
        limites: wgpu::Limits,
    ) -> Result<Self, ErroAoAbrir> {
        // ⏱️ O carimbo de tempo da GPU, só onde o adaptador oferece e só no
        // desktop: é a ferramenta de desempenho do rodapé que o lê. O
        // `VLB_SEM_CARIMBOS=1` simula uma GPU sem suporte — é como se confere
        // que o resto da ferramenta continua de pé sem ele.
        #[cfg(not(target_arch = "wasm32"))]
        let carimbos = crate::cronometro::suportado(adaptador)
            && std::env::var_os("VLB_SEM_CARIMBOS").is_none();
        #[cfg(target_arch = "wasm32")]
        let carimbos = false;
        let (dispositivo, fila) = adaptador
            .request_device(
                &wgpu::DeviceDescriptor {
                    label: Some("VintageLightbox GPU"),
                    required_features: if carimbos {
                        wgpu::Features::TIMESTAMP_QUERY
                    } else {
                        wgpu::Features::empty()
                    },
                    required_limits: limites,
                    memory_hints: wgpu::MemoryHints::Performance,
                },
                None,
            )
            .await
            .map_err(ErroAoAbrir::Dispositivo)?;

        // 🚨 **Um shader que não compila vira erro, e não pânico.** Sem escopo,
        // o wgpu entrega o erro ao tratador padrão, que derruba a thread. No
        // DirectX 12 quem compila é o FXC da Microsoft, e não o compilador dos
        // outros backends: se ele recusar o nosso WGSL, `abrir_por` tenta o
        // próximo backend em vez de a Revelação ficar sem motor.
        dispositivo.push_error_scope(wgpu::ErrorFilter::Validation);

        // 🚨 O `struct Params` do WGSL tem de casar com o `Ajustes`, campo a
        // campo: o `uniform` viaja como bytes crus e liga por **posição**, não
        // por nome. Quem prende isso é
        // `o_wgsl_declara_os_mesmos_46_campos_na_mesma_ordem`.
        let pipeline = match entrada {
            Entrada::Compute => {
                let modulo = dispositivo.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("Image Adjustments Shader (compute)"),
                    source: wgpu::ShaderSource::Wgsl(SHADER_COMPUTE.into()),
                });
                // 🚨 Explícito também aqui: o layout automático declara toda
                // `texture_2d<f32>` como filtrável, e as tabelas do Lightroom são
                // `R32Float`, que não é.
                let layout_do_grupo =
                    criar_layout_do_grupo(&dispositivo, wgpu::ShaderStages::COMPUTE);
                let layout = dispositivo.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("Compute Pipeline Layout"),
                    bind_group_layouts: &[&layout_do_grupo],
                    push_constant_ranges: &[],
                });
                Pipeline::Compute(dispositivo.create_compute_pipeline(
                    &wgpu::ComputePipelineDescriptor {
                        label: Some("Image Processing Pipeline"),
                        layout: Some(&layout),
                        module: &modulo,
                        entry_point: Some("main"),
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                        cache: None,
                    },
                ))
            }
            Entrada::Fragmento => {
                let modulo = dispositivo.create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("Image Adjustments Shader (fragment)"),
                    source: wgpu::ShaderSource::Wgsl(SHADER_FRAGMENTO.into()),
                });
                // Explícito, e não `layout: None`: o mesmo bind group serve a
                // todos os pipelines por formato, e layouts implícitos são um
                // por pipeline.
                let layout_do_grupo =
                    criar_layout_do_grupo(&dispositivo, wgpu::ShaderStages::FRAGMENT);
                let layout = dispositivo.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("Fragment Pipeline Layout"),
                    bind_group_layouts: &[&layout_do_grupo],
                    push_constant_ranges: &[],
                });
                Pipeline::Fragmento {
                    modulo,
                    layout_do_grupo,
                    layout,
                    por_formato: HashMap::new(),
                }
            }
        };
        if let Some(erro) = dispositivo.pop_error_scope().await {
            return Err(ErroAoAbrir::Shader(erro.to_string()));
        }

        let info = InfoDoAdaptador::de(&adaptador.get_info(), carimbos);
        let backend = info.backend;
        let cronometro = carimbos.then(|| crate::cronometro::Cronometro::novo(&dispositivo, &fila));

        Ok(Self {
            cronometro,
            medir: false,
            tempos: TemposDoMotor::default(),
            info,
            dispositivo,
            fila,
            pipeline,
            cache: LruCache::new(NonZeroUsize::new(5).expect("5 não é zero")),
            corte: Corte::inteiro(),
            locais: ParametrosLocais::default(),
            mascaras_suportadas: crate::mascaras::suportado(adaptador),
            rasterizador: None,
            medidas: MedidasDosLocais::default(),
            backend,
            enquadrador: None,
        })
    }

    /// Qual API gráfica respondeu.
    pub fn backend(&self) -> &'static str {
        self.backend
    }

    /// Quem é a GPU, e se ela carimba passadas.
    pub fn info(&self) -> &InfoDoAdaptador {
        &self.info
    }

    /// Liga ou desliga o carimbo das passadas. Desligado (o padrão), a
    /// revelação é exatamente a de antes: nenhum `timestamp_writes`.
    pub fn definir_medicao(&mut self, medir: bool) {
        self.medir = medir;
    }

    /// O que a última [`Motor::revelar`] custou, por etapa.
    pub fn ultimos_tempos(&self) -> TemposDoMotor {
        self.tempos
    }

    /// Por onde este motor entra no shader.
    pub fn entrada(&self) -> Entrada {
        match self.pipeline {
            Pipeline::Compute(_) => Entrada::Compute,
            Pipeline::Fragmento { .. } => Entrada::Fragmento,
        }
    }

    /// Os limites do dispositivo aberto — o maior lado de textura, em especial.
    pub fn limites(&self) -> wgpu::Limits {
        self.dispositivo.limits()
    }

    /// O dispositivo, para quem precisa configurar uma superfície com ele.
    pub fn dispositivo(&self) -> &wgpu::Device {
        &self.dispositivo
    }

    /// A fila, para quem submete os **próprios** comandos com este dispositivo.
    ///
    /// 🔑 É o que permite compor o que este motor revelou sem abrir um segundo
    /// dispositivo: a tela do cliente (`tela-do-cliente-web`) revela cada foto numa
    /// textura com [`Self::desenhar`] e compõe as duas na superfície com um
    /// pipeline dela. Dois dispositivos não compartilham textura nenhuma.
    pub fn fila(&self) -> &wgpu::Queue {
        &self.fila
    }

    /// Sem efeito desde 2/out/2026. Era a escala dos módulos locais do estágio
    /// darktable, que saiu do motor; fica porque o site (`revelacao-web`,
    /// `tela-do-cliente-web`) ainda a chama — sai junto com a próxima versão dele.
    pub fn definir_escala_do_original(&mut self, _escala: f32) {}

    /// Sem efeito desde 2/out/2026: o relógio adiava as grades bilaterais do
    /// estágio darktable. Fica pelo mesmo motivo de
    /// [`Motor::definir_escala_do_original`].
    pub fn definir_relogio(&mut self, _agora_ms: Option<f64>) {}

    /// Sempre `false` desde 2/out/2026 (não há mais grade para refazer). Fica
    /// porque o `aplicar` do site devolve isto ao JavaScript.
    pub fn grades_pendentes(&self) -> bool {
        false
    }

    /// O enquadramento da foto que vai ser revelada — é onde as vinhetas moram.
    ///
    /// 🚨 **O shader revela a foto inteira, e as vinhetas são do recorte.** Quem
    /// recorta continua sendo [`crate::transformacao::aplicar`], depois — o ruído
    /// e a nitidez leem a foto inteira, e a prévia do
    /// editor do site recorta por CSS. O corte entra aqui só para as duas
    /// vinhetas (a de lente e a pós-corte) medirem centro, proporção e escala
    /// no quadro do arquivo ([`Corte::quadro`]). Sem isto, uma foto 3:2 recortada
    /// em 3:4 saía com a vinheta centrada e na proporção da foto inteira —
    /// laterais do recorte limpas (dono, 2026-09-13).
    ///
    /// ⚠️ **Vale até ser trocado**, como [`Motor::definir_locais`]:
    /// quem revela fotos diferentes no mesmo motor define antes de cada uma.
    /// Padrão: [`Corte::inteiro`], em que as vinhetas saem bit a bit as de antes.
    pub fn definir_corte(&mut self, corte: &Corte) {
        self.corte = corte.clone();
    }

    /// A revelação local da foto que vai ser revelada: máscaras e retoques.
    ///
    /// 🔑 **Vale até ser trocada**, como [`Motor::definir_corte`]: quem revela
    /// fotos diferentes no mesmo motor define antes de cada uma. Revelação vazia
    /// (o padrão) deixa o pixel bit a bit o de antes.
    ///
    /// As texturas de máscara são refeitas a partir dela no tamanho da imagem de
    /// cada revelação — ver `mascaras.rs`. Devolve erro, e **não** guarda a
    /// revelação, quando a GPU não desenha máscara: a exportação falha em vez de
    /// sair sem o que o operador pintou.
    pub fn definir_locais(&mut self, locais: &ParametrosLocais) -> Result<(), ErroDeMascara> {
        // 🔑 As ocultas e as vazias saem aqui, para todo cliente: ninguém
        // precisa lembrar de filtrar antes de mandar.
        let locais = locais.para_o_motor();
        if !locais.camadas.is_empty() && !self.mascaras_suportadas {
            self.locais = ParametrosLocais::default();
            return Err(ErroDeMascara::SemSuporte);
        }
        if self.locais != locais {
            self.locais = locais;
        }
        Ok(())
    }

    /// O que a última revelação fez com as máscaras: camadas refeitas,
    /// componentes rasterizados e bytes em textura.
    pub fn medidas_dos_locais(&self) -> MedidasDosLocais {
        self.medidas
    }

    /// Solta as texturas e os buffers das fotos já reveladas.
    ///
    /// O motor guarda os recursos dos cinco últimos tamanhos, para trocar de
    /// foto sem criar tudo de novo. No desktop isso é barato; num celular, a
    /// memória de vídeo é a mesma dos apps, e uma foto de 24 MP deixa centenas
    /// de megabytes presos depois de salva. A próxima revelação recria o que
    /// precisar e sai igual.
    pub fn soltar_recursos(&mut self) {
        self.cache.clear();
        // A liberação só acontece quando o dispositivo é consultado.
        self.dispositivo.poll(wgpu::Maintain::Poll);
    }

    /// Se este adaptador desenha máscara — ver [`ErroDeMascara::SemSuporte`].
    pub fn mascaras_suportadas(&self) -> bool {
        self.mascaras_suportadas
    }

    /// ⚠️ `camada` é a posição **no motor** — a da revelação passada a
    /// [`Motor::definir_locais`] já sem as ocultas e as vazias; quem tem a
    /// posição na revelação converte com [`ParametrosLocais::indice_no_motor`].
    ///
    /// Os bytes (0–255) de uma camada da máscara, como está na GPU para
    /// imagens `largura × altura` — a sobreposição vermelha da tela ("mostrar
    /// máscara", `O`). `None` se nada foi revelado nesse tamanho, ou se a
    /// camada não existe.
    ///
    /// Lê o **cache**, sem refazer: chame depois de revelar com a revelação.
    pub async fn ler_mascara_async(
        &mut self,
        largura: u32,
        altura: u32,
        camada: u32,
    ) -> Option<Vec<u8>> {
        if camada as usize >= self.locais.camadas.len() {
            return None;
        }
        let recursos = self.cache.get(&(largura, altura))?;
        let textura = &recursos.mascaras.textura;
        if (textura.width(), textura.height()) != (largura, altura)
            || camada >= textura.depth_or_array_layers()
        {
            return None;
        }
        let alinhado = largura.div_ceil(256) * 256;
        let buffer = self.dispositivo.create_buffer(&wgpu::BufferDescriptor {
            label: Some("leitura da máscara"),
            size: (alinhado * altura) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self.dispositivo.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            wgpu::ImageCopyTexture {
                texture: textura,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: 0,
                    y: 0,
                    z: camada,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::ImageCopyBuffer {
                buffer: &buffer,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(alinhado),
                    rows_per_image: Some(altura),
                },
            },
            wgpu::Extent3d {
                width: largura,
                height: altura,
                depth_or_array_layers: 1,
            },
        );
        self.fila.submit(std::iter::once(encoder.finish()));
        let fatia = buffer.slice(..);
        let (avisa, espera) = futures_channel::oneshot::channel();
        fatia.map_async(wgpu::MapMode::Read, move |r| {
            let _ = avisa.send(r);
        });
        if esperar_o_mapeamento(&self.dispositivo, &self.fila, espera)
            .await
            .is_none()
        {
            buffer.unmap();
            return None;
        }
        let dados = fatia.get_mapped_range();
        let saida = (0..altura)
            .flat_map(|y| {
                let inicio = (y * alinhado) as usize;
                dados[inicio..inicio + largura as usize].to_vec()
            })
            .collect();
        drop(dados);
        buffer.unmap();
        Some(saida)
    }

    /// [`Motor::ler_mascara_async`] bloqueando — para os testes.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(crate) fn ler_camada_da_mascara(
        &mut self,
        largura: u32,
        altura: u32,
        camada: u32,
    ) -> Vec<u8> {
        pollster::block_on(self.ler_mascara_async(largura, altura, camada))
            .expect("revele antes de ler")
    }

    /// Uma passada: sobe o que mudou, despacha, lê de volta.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn revelar(
        &mut self,
        pixels: &Arc<Vec<u8>>,
        largura: u32,
        altura: u32,
        ajustes: &Ajustes,
    ) -> Option<DynamicImage> {
        pollster::block_on(self.revelar_async(pixels, largura, altura, ajustes))
    }

    /// [`Motor::revelar`] sem bloquear: é o que o navegador consegue esperar.
    pub async fn revelar_async(
        &mut self,
        pixels: &Arc<Vec<u8>>,
        largura: u32,
        altura: u32,
        ajustes: &Ajustes,
    ) -> Option<DynamicImage> {
        let quadro = self.corte.quadro(largura, altura);
        let relogio = crate::cronometro::relogio_ms;
        let comeco = relogio();
        let Motor {
            dispositivo,
            fila,
            pipeline,
            cache,
            locais,
            rasterizador,
            medidas,
            cronometro,
            medir,
            tempos,
            ..
        } = self;
        let recursos = preparar(
            dispositivo,
            fila,
            pipeline,
            cache,
            pixels,
            largura,
            altura,
            ajustes,
            &quadro,
        );
        let preparado = relogio();
        // Só mede com a ferramenta gravando e com a leitura anterior de volta.
        let mut cronometro = cronometro.as_mut().filter(|_| *medir);
        let medindo = cronometro.as_deref_mut().is_some_and(|c| c.comecar());

        let mut encoder = dispositivo.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Revelação Encoder"),
        });
        atualizar_mascaras(
            dispositivo,
            fila,
            pipeline,
            &mut encoder,
            recursos,
            rasterizador,
            locais,
            largura,
            altura,
            medidas,
        );

        let vista_de_saida = recursos
            .textura_saida
            .create_view(&wgpu::TextureViewDescriptor::default());
        crate::cronometro::na_etapa(crate::cronometro::EtapaDaGpu::Revelacao, || {
            despachar(
                dispositivo,
                pipeline,
                &mut encoder,
                recursos,
                largura,
                altura,
                &vista_de_saida,
                FORMATO_DE_LEITURA,
            )
        });

        encoder.copy_texture_to_buffer(
            wgpu::ImageCopyTexture {
                texture: &recursos.textura_saida,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::ImageCopyBuffer {
                buffer: &recursos.buffer_saida,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(recursos.bytes_por_linha_alinhado),
                    rows_per_image: Some(altura),
                },
            },
            wgpu::Extent3d {
                width: largura,
                height: altura,
                depth_or_array_layers: 1,
            },
        );

        if medindo {
            if let Some(c) = cronometro.as_deref_mut() {
                c.encerrar(&mut encoder);
            }
        }
        fila.submit(std::iter::once(encoder.finish()));
        if medindo {
            if let Some(c) = cronometro.as_deref_mut() {
                c.pedir_leitura();
            }
        }
        let enviado = relogio();

        let fatia = recursos.buffer_saida.slice(..);
        let (avisa, espera) = futures_channel::oneshot::channel();
        fatia.map_async(wgpu::MapMode::Read, move |r| {
            let _ = avisa.send(r);
        });
        // 🚨 **Mapeamento que falhou desmapeia antes de sair.** O `map_async`
        // marca o buffer como mapeado na hora do pedido, e só o `unmap` desfaz
        // a marca. Com o `?` direto, a GPU perdida (driver que reinicia, device
        // lost) deixava o buffer marcado, e a foto SEGUINTE batia no
        // `assert_eq!(initial_range, 0..0, "Buffer is already mapped")` do wgpu:
        // pânico, `RuntimeError: unreachable`, e o wasm inteiro morto até
        // recarregar a página. Achado pelo estresse `gpu-perdida` do e-commerce
        // (2026-09-13). Assim a falha volta como `None` — erro de uma foto,
        // que quem chama pode tratar reabrindo o motor.
        if esperar_o_mapeamento(dispositivo, fila, espera)
            .await
            .is_none()
        {
            recursos.buffer_saida.unmap();
            return None;
        }
        let voltou = relogio();
        // O `poll(Wait)` acima já levou a GPU ao fim: os carimbos voltaram
        // junto. Se não, ficam para a próxima — sem esperar aqui.
        let gpu = cronometro.and_then(|c| c.colher());

        let dados = fatia.get_mapped_range();
        let saida = sem_enchimento(
            &dados,
            recursos.bytes_por_linha,
            recursos.bytes_por_linha_alinhado,
            altura,
        );
        drop(dados);
        recursos.buffer_saida.unmap();
        let fim = relogio();
        *tempos = TemposDoMotor {
            preparo_ms: (preparado - comeco) as f32,
            gravacao_ms: (enviado - preparado) as f32,
            espera_ms: (voltou - enviado) as f32,
            leitura_ms: (fim - voltou) as f32,
            subiu_textura: recursos.subiu_agora,
            gpu,
        };

        Some(DynamicImage::ImageRgba8(image::RgbaImage::from_raw(
            largura, altura, saida,
        )?))
    }

    /// Revela e **enquadra na GPU**, para a tela — ver [`crate::enquadrador`].
    ///
    /// O que volta já está espelhado, girado, endireitado e recortado pelo
    /// [`Corte`] de [`Motor::definir_corte`], no tamanho da saída e na ordem de
    /// canais pedida: nada fica para a CPU fazer antes de desenhar. Com
    /// [`PedidoDeTela::inteira`], a foto inteira em RGBA (a mesma de
    /// [`Motor::revelar`]) vem junto, na mesma ida à GPU.
    ///
    /// `None` quando a GPU falha (dispositivo perdido), como [`Motor::revelar`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn revelar_para_tela(
        &mut self,
        pixels: &Arc<Vec<u8>>,
        largura: u32,
        altura: u32,
        ajustes: &Ajustes,
        pedido: PedidoDeTela,
    ) -> Option<RevelacaoParaTela> {
        pollster::block_on(self.revelar_para_tela_async(pixels, largura, altura, ajustes, pedido))
    }

    /// [`Motor::revelar_para_tela`] sem bloquear.
    pub async fn revelar_para_tela_async(
        &mut self,
        pixels: &Arc<Vec<u8>>,
        largura: u32,
        altura: u32,
        ajustes: &Ajustes,
        pedido: PedidoDeTela,
    ) -> Option<RevelacaoParaTela> {
        let quadro = self.corte.quadro(largura, altura);
        let relogio = crate::cronometro::relogio_ms;
        let comeco = relogio();
        let enquadrador = self
            .enquadrador
            .get_or_insert_with(|| crate::enquadrador::Enquadrador::novo(&self.dispositivo));
        let Motor {
            dispositivo,
            fila,
            pipeline,
            cache,
            locais,
            rasterizador,
            medidas,
            cronometro,
            medir,
            tempos,
            corte,
            ..
        } = self;
        let recursos = preparar(
            dispositivo,
            fila,
            pipeline,
            cache,
            pixels,
            largura,
            altura,
            ajustes,
            &quadro,
        );
        let preparado = relogio();
        let mut cronometro = cronometro.as_mut().filter(|_| *medir);
        let medindo = cronometro.as_deref_mut().is_some_and(|c| c.comecar());

        let mut encoder = dispositivo.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Revelação Encoder (tela)"),
        });
        atualizar_mascaras(
            dispositivo,
            fila,
            pipeline,
            &mut encoder,
            recursos,
            rasterizador,
            locais,
            largura,
            altura,
            medidas,
        );
        let vista_de_saida = recursos
            .textura_saida
            .create_view(&wgpu::TextureViewDescriptor::default());
        crate::cronometro::na_etapa(crate::cronometro::EtapaDaGpu::Revelacao, || {
            despachar(
                dispositivo,
                pipeline,
                &mut encoder,
                recursos,
                largura,
                altura,
                &vista_de_saida,
                FORMATO_DE_LEITURA,
            )
        });
        if pedido.inteira {
            encoder.copy_texture_to_buffer(
                wgpu::ImageCopyTexture {
                    texture: &recursos.textura_saida,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::ImageCopyBuffer {
                    buffer: &recursos.buffer_saida,
                    layout: wgpu::ImageDataLayout {
                        offset: 0,
                        bytes_per_row: Some(recursos.bytes_por_linha_alinhado),
                        rows_per_image: Some(altura),
                    },
                },
                wgpu::Extent3d {
                    width: largura,
                    height: altura,
                    depth_or_array_layers: 1,
                },
            );
        }
        // O enquadramento conta como parte da revelação no cronômetro: é a
        // passada que substitui o recorte da CPU.
        let saida = crate::cronometro::na_etapa(crate::cronometro::EtapaDaGpu::Revelacao, || {
            enquadrador.gravar(
                dispositivo,
                fila,
                &mut encoder,
                &recursos.textura_saida,
                (largura, altura),
                corte,
                pedido.recortar,
                pedido.ordem,
            )
        });
        if medindo {
            if let Some(c) = cronometro.as_deref_mut() {
                c.encerrar(&mut encoder);
            }
        }
        fila.submit(std::iter::once(encoder.finish()));
        if medindo {
            if let Some(c) = cronometro.as_deref_mut() {
                c.pedir_leitura();
            }
        }
        let enviado = relogio();

        // Os dois mapeamentos são pedidos antes de esperar: um `poll(Wait)`
        // leva a GPU ao fim dos dois.
        let fatia_da_tela = saida.buffer.slice(..);
        let (avisa, espera_da_tela) = futures_channel::oneshot::channel();
        fatia_da_tela.map_async(wgpu::MapMode::Read, move |r| {
            let _ = avisa.send(r);
        });
        let fatia_inteira = pedido.inteira.then(|| recursos.buffer_saida.slice(..));
        let espera_inteira = fatia_inteira.as_ref().map(|fatia| {
            let (avisa, espera) = futures_channel::oneshot::channel();
            fatia.map_async(wgpu::MapMode::Read, move |r| {
                let _ = avisa.send(r);
            });
            espera
        });
        // 🚨 Mapeamento que falhou desmapeia antes de sair — ver `revelar_async`.
        let tela_ok = esperar_o_mapeamento(dispositivo, fila, espera_da_tela)
            .await
            .is_some();
        let inteira_ok = match espera_inteira {
            Some(espera) => esperar_o_mapeamento(dispositivo, fila, espera)
                .await
                .is_some(),
            None => true,
        };
        if !(tela_ok && inteira_ok) {
            saida.buffer.unmap();
            if pedido.inteira {
                recursos.buffer_saida.unmap();
            }
            return None;
        }
        let voltou = relogio();
        let gpu = cronometro.and_then(|c| c.colher());

        let (largura_da_tela, altura_da_tela) = (saida.textura.width(), saida.textura.height());
        let bytes = {
            let dados = fatia_da_tela.get_mapped_range();
            sem_enchimento(
                &dados,
                saida.bytes_por_linha,
                saida.bytes_por_linha_alinhado,
                altura_da_tela,
            )
        };
        saida.buffer.unmap();
        let inteira = match fatia_inteira {
            Some(fatia) => {
                let dados = fatia.get_mapped_range();
                let pixels = sem_enchimento(
                    &dados,
                    recursos.bytes_por_linha,
                    recursos.bytes_por_linha_alinhado,
                    altura,
                );
                drop(dados);
                recursos.buffer_saida.unmap();
                Some(DynamicImage::ImageRgba8(image::RgbaImage::from_raw(
                    largura, altura, pixels,
                )?))
            }
            None => None,
        };
        let fim = relogio();
        *tempos = TemposDoMotor {
            preparo_ms: (preparado - comeco) as f32,
            gravacao_ms: (enviado - preparado) as f32,
            espera_ms: (voltou - enviado) as f32,
            leitura_ms: (fim - voltou) as f32,
            subiu_textura: recursos.subiu_agora,
            gpu,
        };
        Some(RevelacaoParaTela {
            tela: ImagemDaTela {
                largura: largura_da_tela,
                altura: altura_da_tela,
                ordem: pedido.ordem,
                bytes,
            },
            inteira,
        })
    }

    /// Revela **para um alvo de quem chama**, sem ler de volta — a superfície
    /// de um canvas, no navegador.
    ///
    /// O alvo tem de ter o tamanho da imagem: o triângulo cobre o alvo inteiro
    /// e cada fragmento lê o pixel de mesma coordenada. `None` se o motor for de
    /// compute (não há render pass para escrever no alvo) ou se o formato não
    /// puder ser alvo de cor.
    pub fn desenhar(
        &mut self,
        pixels: &Arc<Vec<u8>>,
        largura: u32,
        altura: u32,
        ajustes: &Ajustes,
        alvo: &wgpu::TextureView,
        formato: wgpu::TextureFormat,
    ) -> Option<()> {
        if !matches!(self.pipeline, Pipeline::Fragmento { .. }) {
            return None;
        }
        let quadro = self.corte.quadro(largura, altura);
        let Motor {
            dispositivo,
            fila,
            pipeline,
            cache,
            locais,
            rasterizador,
            medidas,
            ..
        } = self;
        let recursos = preparar(
            dispositivo,
            fila,
            pipeline,
            cache,
            pixels,
            largura,
            altura,
            ajustes,
            &quadro,
        );
        let mut encoder = dispositivo.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Revelação Encoder (superfície)"),
        });
        atualizar_mascaras(
            dispositivo,
            fila,
            pipeline,
            &mut encoder,
            recursos,
            rasterizador,
            locais,
            largura,
            altura,
            medidas,
        );
        despachar(
            dispositivo,
            pipeline,
            &mut encoder,
            recursos,
            largura,
            altura,
            alvo,
            formato,
        );
        fila.submit(std::iter::once(encoder.finish()));
        Some(())
    }
}

/// Os pixels da imagem a partir do buffer lido da GPU.
///
/// A GPU devolve cada linha alinhada em 256 bytes; a imagem não tem esse
/// enchimento. Copiar o buffer inteiro daria uma foto com listras deslocadas —
/// e quanto mais estreita, mais torta.
fn sem_enchimento(dados: &[u8], bytes_por_linha: u32, alinhado: u32, altura: u32) -> Vec<u8> {
    let total = (bytes_por_linha * altura) as usize;
    let mut saida = Vec::with_capacity(total);
    if bytes_por_linha == alinhado {
        // Largura múltipla de 64 px: não há enchimento, e o buffer já é a
        // imagem — uma cópia só, em vez de uma por linha.
        saida.extend_from_slice(&dados[..total]);
    } else {
        for y in 0..altura {
            let inicio = (y * alinhado) as usize;
            saida.extend_from_slice(&dados[inicio..inicio + bytes_por_linha as usize]);
        }
    }
    saida
}

/// Garante os recursos do tamanho, sobe os pixels se mudaram e grava os ajustes.
#[allow(clippy::too_many_arguments)]
fn preparar<'a>(
    dispositivo: &wgpu::Device,
    fila: &wgpu::Queue,
    pipeline: &Pipeline,
    cache: &'a mut LruCache<(u32, u32), Recursos>,
    pixels: &Arc<Vec<u8>>,
    largura: u32,
    altura: u32,
    ajustes: &Ajustes,
    quadro: &Quadro,
) -> &'a mut Recursos {
    if !cache.contains(&(largura, altura)) {
        cache.put(
            (largura, altura),
            criar_recursos(dispositivo, fila, pipeline, largura, altura),
        );
    }
    let recursos = cache
        .get_mut(&(largura, altura))
        .expect("acabou de entrar no cache");

    let precisa_subir = match &recursos.ultimos_pixels {
        Some(ultimos) => !Arc::ptr_eq(ultimos, pixels),
        None => true,
    };

    if precisa_subir {
        fila.write_texture(
            wgpu::ImageCopyTexture {
                texture: &recursos.textura_entrada,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(recursos.bytes_por_linha),
                rows_per_image: Some(altura),
            },
            wgpu::Extent3d {
                width: largura,
                height: altura,
                depth_or_array_layers: 1,
            },
        );
        recursos.ultimos_pixels = Some(pixels.clone());
    }
    recursos.subiu_agora = precisa_subir;

    // A guia da Claridade, da Textura e do Remover névoa: só quando um dos três
    // está em uso, e uma vez por foto — arrastar o slider não a refaz.
    let guia_em_dia = recursos
        .pixels_da_guia
        .as_ref()
        .is_some_and(|p| Arc::ptr_eq(p, pixels));
    if ajustes.usa_a_guia() && !guia_em_dia {
        let guia = crate::guia::calcular(pixels, largura, altura);
        recursos.textura_guia = textura_da_guia(dispositivo, Some(fila), Some(&guia));
        fila.write_buffer(
            &recursos.buffer_guia,
            0,
            bytemuck::cast_slice(&[guia.luz_do_ceu, 1.0, 0.0, 0.0]),
        );
        recursos.pixels_da_guia = Some(pixels.clone());
        recursos.grupo = montar_grupo(
            dispositivo,
            pipeline,
            entrada_efetiva(recursos),
            &recursos.textura_saida,
            &recursos.buffer_ajustes,
            &recursos.buffer_quadro,
            &recursos.mascaras,
            &recursos.textura_guia,
            &recursos.buffer_guia,
            &recursos.textura_tabelas,
        );
    }
    fila.write_buffer(&recursos.buffer_ajustes, 0, bytemuck::bytes_of(ajustes));
    fila.write_buffer(
        &recursos.buffer_quadro,
        0,
        bytemuck::cast_slice(&quadro.para_gpu()),
    );
    recursos
}

/// Leva as máscaras deste tamanho a dizer o mesmo que a revelação, no mesmo
/// encoder da revelação (os passes de máscara vêm antes), e refaz o bind group
/// quando a textura foi recriada.
#[allow(clippy::too_many_arguments)]
fn atualizar_mascaras(
    dispositivo: &wgpu::Device,
    fila: &wgpu::Queue,
    pipeline: &Pipeline,
    encoder: &mut wgpu::CommandEncoder,
    recursos: &mut Recursos,
    rasterizador: &mut Option<Rasterizador>,
    locais: &ParametrosLocais,
    largura: u32,
    altura: u32,
    medidas: &mut MedidasDosLocais,
) {
    if !locais.vazia() && rasterizador.is_none() {
        *rasterizador = Some(Rasterizador::novo(dispositivo));
    }
    let recriou = crate::cronometro::na_etapa(crate::cronometro::EtapaDaGpu::Mascaras, || {
        recursos.mascaras.atualizar(
            dispositivo,
            fila,
            encoder,
            rasterizador.as_ref(),
            locais,
            largura,
            altura,
            medidas,
        )
    });
    // Os retoques vêm antes da revelação no mesmo encoder: leem a entrada (ou
    // o retoque anterior) e escrevem outra textura, nunca a que leem.
    let pixels = recursos.ultimos_pixels.clone();
    let trocou_a_entrada =
        crate::cronometro::na_etapa(crate::cronometro::EtapaDaGpu::Retoques, || {
            recursos.retoques.atualizar(
                dispositivo,
                fila,
                encoder,
                rasterizador.as_ref(),
                &recursos.textura_entrada,
                pixels.as_ref(),
                &locais.retoques,
                largura,
                altura,
                medidas,
            )
        });
    medidas.bytes += recursos.retoques.bytes();
    if recriou || trocou_a_entrada {
        recursos.grupo = montar_grupo(
            dispositivo,
            pipeline,
            entrada_efetiva(recursos),
            &recursos.textura_saida,
            &recursos.buffer_ajustes,
            &recursos.buffer_quadro,
            &recursos.mascaras,
            &recursos.textura_guia,
            &recursos.buffer_guia,
            &recursos.textura_tabelas,
        );
    }
}

/// Grava no encoder a passada do shader — compute ou render — sobre `alvo`.
///
/// No compute o `alvo` é ignorado: a saída é a storage texture do bind group.
#[allow(clippy::too_many_arguments)]
fn despachar(
    dispositivo: &wgpu::Device,
    pipeline: &mut Pipeline,
    encoder: &mut wgpu::CommandEncoder,
    recursos: &Recursos,
    largura: u32,
    altura: u32,
    alvo: &wgpu::TextureView,
    formato: wgpu::TextureFormat,
) {
    match pipeline {
        Pipeline::Compute(pipeline) => {
            crate::cronometro::com_escritas_de_compute(|timestamp_writes| {
                let mut passe = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: Some("Image Processing Pass"),
                    timestamp_writes,
                });
                passe.set_pipeline(pipeline);
                passe.set_bind_group(0, &recursos.grupo, &[]);
                // Grupos de 16×16, como o `@workgroup_size` do WGSL declara. A divisão
                // arredonda para cima: com 17 pixels de largura o último grupo trabalha
                // pela metade, e é o shader que descarta quem cair fora.
                passe.dispatch_workgroups(largura.div_ceil(16), altura.div_ceil(16), 1);
            });
        }
        Pipeline::Fragmento {
            modulo,
            layout,
            por_formato,
            ..
        } => {
            let pipeline = por_formato
                .entry(formato)
                .or_insert_with(|| pipeline_de_fragmento(dispositivo, modulo, layout, formato));
            let mut passe = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Image Processing Pass (fragment)"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: alvo,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            passe.set_pipeline(pipeline);
            passe.set_bind_group(0, &recursos.grupo, &[]);
            // Um triângulo que cobre o alvo inteiro: três vértices, sem buffer.
            passe.draw(0..3, 0..1);
        }
    }
}

fn pipeline_de_fragmento(
    dispositivo: &wgpu::Device,
    modulo: &wgpu::ShaderModule,
    layout: &wgpu::PipelineLayout,
    formato: wgpu::TextureFormat,
) -> wgpu::RenderPipeline {
    dispositivo.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("Image Processing Pipeline (fragment)"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: modulo,
            entry_point: Some("vs"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: modulo,
            entry_point: Some("fs"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: formato,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            strip_index_format: None,
            front_face: wgpu::FrontFace::Ccw,
            cull_mode: None,
            unclipped_depth: false,
            polygon_mode: wgpu::PolygonMode::Fill,
            conservative: false,
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview: None,
        cache: None,
    })
}

/// O resultado do `map_async`, do jeito que cada lado consegue esperar.
type Mapeamento = Result<(), wgpu::BufferAsyncError>;

// 🚨 **O flush do contexto WebGL2, emprestado por quem tem o canvas.**
//
// Sem ele a revelação **dentro de um Worker** no WebGL2 não termina nunca
// (balcão do dono, Firefox, 18/set/2026). O navegador diz o motivo:
//
// ```text
// WebGL warning: getSyncParameter: ClientWaitSync with timeout=0 … called 100
//   times without SYNC_FLUSH_COMMANDS_BIT. If you do not flush, this sync
//   object is not guaranteed to ever complete.
// ```
//
// O `poll` do wgpu pergunta ao fence **sem** mandar os comandos para a GPU. Na
// thread da tela o compositor do navegador faz esse envio a cada quadro — é
// por isso que o editor revela normalmente na mesma máquina. Num Worker não há
// compositor, e o fence espera um trabalho que nunca saiu da fila.
//
// ⚠️ **O wgpu não expõe o flush** (um `submit` vazio não basta: medido), então
// quem tem o `OffscreenCanvas` — `revelacao-web` — registra aqui a chamada
// `gl.flush()` do contexto de verdade. Sem registro, nada muda: é o caso do
// WebGPU, onde o `Promise` do `mapAsync` resolve sozinho.
#[cfg(target_arch = "wasm32")]
thread_local! {
    static FLUSH_DA_GPU: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Registra o flush do contexto WebGL2 desta thread (ver [`FLUSH_DA_GPU`]).
#[cfg(target_arch = "wasm32")]
pub fn registrar_flush_da_gpu(flush: Box<dyn Fn()>) {
    FLUSH_DA_GPU.with(|guardado| *guardado.borrow_mut() = Some(flush));
}

#[cfg(target_arch = "wasm32")]
fn flush_da_gpu() {
    FLUSH_DA_GPU.with(|guardado| {
        if let Some(flush) = guardado.borrow().as_ref() {
            flush();
        }
    });
}

/// No desktop, bloqueia até a GPU terminar: o callback dispara dentro do `poll`.
#[cfg(not(target_arch = "wasm32"))]
async fn esperar_o_mapeamento(
    dispositivo: &wgpu::Device,
    _fila: &wgpu::Queue,
    espera: futures_channel::oneshot::Receiver<Mapeamento>,
) -> Option<()> {
    dispositivo.poll(wgpu::Maintain::Wait);
    espera.await.ok()?.ok()
}

/// No navegador, não há como bloquear — e o WebGL2 só atualiza o estado dos
/// fences **entre tarefas** do laço de eventos. Então: um `poll` sem esperar,
/// e se o callback ainda não veio, ceder a vez ao navegador e tentar de novo.
/// No WebGPU o callback vem pelo `Promise` do `mapAsync`, e o mesmo laço serve.
///
/// # 🚨 O `submit` vazio a cada volta, e por que ele existe
///
/// Sem ele, **a revelação dentro de um Worker no WebGL2 nunca termina**
/// (balcão do dono, Firefox, 18/set/2026). O próprio navegador diz o motivo:
///
/// ```text
/// WebGL warning: getSyncParameter: ClientWaitSync with timeout=0 … called 100
///   times without SYNC_FLUSH_COMMANDS_BIT. If you do not flush, this sync
///   object is not guaranteed to ever complete.
/// ```
///
/// O `poll` do wgpu pergunta ao fence sem mandar os comandos para a GPU. Na
/// thread da tela isso passa despercebido porque o compositor faz o flush a
/// cada quadro — é por isso que o editor revela normalmente na mesma máquina.
/// Dentro de um Worker não há compositor, ninguém dá flush, e o fence fica
/// esperando um trabalho que nunca saiu da fila: a foto não volta, e o prazo de
/// dois minutos da tela só troca o sintoma de lugar.
///
/// 🔑 **Um `submit` vazio é o flush que o wgpu não expõe.** Ele não desenha
/// nada; o que importa é o que o backend GL faz por baixo dele — empurrar os
/// comandos pendentes. Custa uma chamada por volta do laço, e só é feito
/// enquanto o resultado não chegou.
#[cfg(target_arch = "wasm32")]
async fn esperar_o_mapeamento(
    dispositivo: &wgpu::Device,
    fila: &wgpu::Queue,
    mut espera: futures_channel::oneshot::Receiver<Mapeamento>,
) -> Option<()> {
    loop {
        // O `submit` vazio sozinho **não** resolve (medido no Firefox sem
        // WebGPU): quem manda os comandos para a GPU é o `flush` do contexto.
        fila.submit(std::iter::empty());
        flush_da_gpu();
        dispositivo.poll(wgpu::Maintain::Poll);
        match espera.try_recv() {
            Ok(Some(resultado)) => return resultado.ok(),
            Ok(None) => gloo_timers::future::TimeoutFuture::new(0).await,
            Err(_) => return None,
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod testes {
    use super::{plano_de_abertura, Tentativa};

    fn backends(plano: &[Tentativa]) -> Vec<wgpu::Backends> {
        plano.iter().map(|t| t.backends).collect()
    }

    /// 🪟 O Windows revela em DirectX 12, na placa da janela, e só depois tenta
    /// o Vulkan — o caminho que deixava a Revelação lenta só lá.
    #[test]
    fn no_windows_o_directx_12_vem_antes_do_vulkan_na_placa_da_janela() {
        let plano = plano_de_abertura(true, None);
        assert_eq!(
            backends(&plano),
            [
                wgpu::Backends::DX12,
                wgpu::Backends::VULKAN,
                wgpu::Backends::all()
            ]
        );
        assert!(
            plano
                .iter()
                .all(|t| t.preferencia == wgpu::PowerPreference::None),
            "a placa é a que o GPUI usa, e não a de alto desempenho"
        );
    }

    /// Mac e Linux ficam como estavam: lá está liso.
    #[test]
    fn fora_do_windows_nada_muda() {
        let plano = plano_de_abertura(false, None);
        assert_eq!(backends(&plano), [wgpu::Backends::all()]);
        assert_eq!(plano[0].preferencia, wgpu::PowerPreference::HighPerformance);
    }

    /// `VLB_GPU` escolhe uma API só; o que ele não conhece é ignorado.
    #[test]
    fn vlb_gpu_forca_uma_api_so() {
        assert_eq!(
            backends(&plano_de_abertura(true, Some("Vulkan"))),
            [wgpu::Backends::VULKAN]
        );
        assert_eq!(
            backends(&plano_de_abertura(true, Some(" dx12 "))),
            [wgpu::Backends::DX12]
        );
        assert_eq!(
            backends(&plano_de_abertura(true, Some("qualquer"))),
            backends(&plano_de_abertura(true, None))
        );
    }

    use super::*;

    /// Espera a thread abrir o dispositivo, e falha se não houver GPU.
    ///
    /// ⚠️ **Falha, e não pula.** O produto declara macOS e Windows, onde sempre
    /// há adaptador; uma máquina rodando esta suíte sem GPU precisa saber que
    /// não está conferindo o motor de revelação. Teste que se cala quando não
    /// pode rodar é teste que some do placar sem ninguém notar.
    fn motor_pronto() -> Motor {
        Motor::abrir().expect("nenhum adaptador de GPU — o motor de revelação não roda aqui")
    }

    fn cinza(lado: u32, valor: u8) -> Arc<Vec<u8>> {
        Arc::new(
            std::iter::repeat_n([valor, valor, valor, 255], (lado * lado) as usize)
                .flatten()
                .collect(),
        )
    }

    /// Os 256 níveis de cinza, um por pixel, em ordem: o pixel `i` vale `i`.
    ///
    /// 🔑 É a amostra que enxerga o que a `amostra()` não enxerga: com um nível
    /// por pixel e nada de vizinhança ligada, a saída de cada pixel é a curva de
    /// tom inteira, ponto a ponto. Degrau e inversão aparecem como diferença
    /// entre pixels consecutivos.
    fn rampa() -> Arc<Vec<u8>> {
        Arc::new(
            (0u32..256)
                .flat_map(|i| [i as u8, i as u8, i as u8, 255])
                .collect(),
        )
    }

    fn revelar_e_colher(motor: &mut Motor, entrada: Arc<Vec<u8>>, ajustes: Ajustes) -> Vec<u8> {
        motor
            .revelar(&entrada, 16, 16, &ajustes)
            .expect("o motor não devolveu imagem")
            .into_rgba8()
            .into_raw()
    }

    /// Um degradê com detalhe fino no terceiro canal: diferença de um pixel
    /// de deslocamento aparece como diferença de nível.
    fn degrade(largura: u32, altura: u32) -> Arc<Vec<u8>> {
        Arc::new(
            (0..altura)
                .flat_map(|y| {
                    (0..largura).flat_map(move |x| {
                        [
                            (x * 255 / largura.max(1)) as u8,
                            (y * 255 / altura.max(1)) as u8,
                            ((x ^ y) % 256) as u8,
                            255,
                        ]
                    })
                })
                .collect(),
        )
    }

    /// Os enquadramentos que a tela pede, um por caminho da CPU.
    fn cortes_de_prova() -> Vec<(&'static str, Corte, bool)> {
        let perspectiva = crate::perspectiva::Perspectiva {
            rotacao: [4.0, -3.0, 1.5],
            ..Default::default()
        };
        vec![
            ("inteiro", Corte::inteiro(), true),
            (
                "reto",
                Corte::novo(0.13, 0.21, 0.5, 0.6, 0, 0.0, false, false),
                true,
            ),
            (
                "girado",
                Corte::novo(0.1, 0.1, 0.7, 0.8, 1, 0.0, false, false),
                true,
            ),
            (
                "espelhado",
                Corte::novo(0.0, 0.0, 1.0, 1.0, 2, 0.0, true, true),
                true,
            ),
            (
                "girado sem recortar",
                Corte::novo(0.1, 0.1, 0.7, 0.8, 3, 0.0, true, false),
                false,
            ),
            (
                "endireitado",
                Corte::novo(0.1, 0.1, 0.8, 0.8, 0, 7.0, false, false),
                true,
            ),
            (
                "endireitado inteiro",
                Corte::novo(0.1, 0.1, 0.8, 0.8, 0, -5.0, false, false),
                false,
            ),
            (
                "perspectiva",
                Corte::novo(0.05, 0.05, 0.9, 0.9, 0, 2.0, false, false)
                    .com_perspectiva(perspectiva),
                true,
            ),
            (
                "perspectiva inteira",
                Corte::novo(0.05, 0.05, 0.9, 0.9, 1, 0.0, false, false)
                    .com_perspectiva(perspectiva),
                false,
            ),
        ]
    }

    /// 🔑 **O enquadramento na GPU dá a foto da CPU.** Sem reamostragem (reto,
    /// girado, espelhado) o pixel é o mesmo byte; com ângulo ou perspectiva o
    /// filtro bilinear da GPU e o da CPU arredondam diferente por um nível aqui
    /// e ali — no máximo 1 % dos pixels passa de dois níveis, e é nas bordas.
    /// E a foto inteira que vem junto é a de `revelar`, byte a byte.
    #[test]
    fn o_enquadramento_na_gpu_e_o_da_cpu() {
        let mut motor = motor_pronto();
        let (l, a) = (97u32, 61);
        let pixels = degrade(l, a);
        let ajustes = Ajustes {
            exposure: 0.3,
            ..Ajustes::default()
        };
        for (nome, corte, recortar) in cortes_de_prova() {
            motor.definir_corte(&corte);
            let pedido = PedidoDeTela {
                recortar,
                ordem: crate::enquadrador::OrdemDosCanais::Rgba,
                inteira: true,
            };
            let r = motor
                .revelar_para_tela(&pixels, l, a, &ajustes, pedido)
                .expect("o motor não devolveu imagem");
            let inteira = r.inteira.expect("a inteira foi pedida");
            let de_sempre = motor
                .revelar(&pixels, l, a, &ajustes)
                .expect("o motor não devolveu imagem");
            assert_eq!(
                inteira.as_bytes(),
                de_sempre.as_bytes(),
                "{nome}: a inteira é a de `revelar`"
            );
            let cpu = crate::transformacao::aplicar(&inteira, &corte, recortar).into_rgba8();
            assert_eq!(
                (r.tela.largura, r.tela.altura),
                cpu.dimensions(),
                "{nome}: o tamanho da saída"
            );
            let gpu = image::RgbaImage::from_raw(r.tela.largura, r.tela.altura, r.tela.bytes)
                .expect("os bytes têm o tamanho da saída");
            let exato = !corte.tem_perspectiva() && corte.angulo() == 0.0;
            let (mut diferentes, mut pior) = (0usize, 0u8);
            for (p, q) in gpu.pixels().zip(cpu.pixels()) {
                let d = (0..4).map(|c| p.0[c].abs_diff(q.0[c])).max().unwrap_or(0);
                if d > 2 {
                    diferentes += 1;
                }
                pior = pior.max(d);
            }
            let total = gpu.pixels().len();
            if exato {
                assert_eq!(pior, 0, "{nome}: sem reamostragem o pixel é o mesmo byte");
            } else {
                assert!(
                    diferentes * 100 <= total,
                    "{nome}: {diferentes} de {total} pixels diferem mais de 2 níveis (pior {pior})"
                );
            }
        }
    }

    /// Em BGRA o vermelho e o azul trocam de lugar — e só eles.
    #[test]
    fn a_ordem_bgra_troca_o_vermelho_com_o_azul() {
        let mut motor = motor_pronto();
        let (l, a) = (65u32, 33);
        let pixels = degrade(l, a);
        motor.definir_corte(&Corte::inteiro());
        let r = motor
            .revelar_para_tela(
                &pixels,
                l,
                a,
                &Ajustes::default(),
                PedidoDeTela {
                    recortar: true,
                    ordem: crate::enquadrador::OrdemDosCanais::Bgra,
                    inteira: false,
                },
            )
            .expect("o motor não devolveu imagem");
        assert!(r.inteira.is_none(), "não foi pedida");
        let mut esperado = pixels.to_vec();
        for p in esperado.as_chunks_mut::<4>().0 {
            p.swap(0, 2);
        }
        assert_eq!(r.tela.bytes, esperado);
    }

    /// 🚨 O neutro tem de sair **igual** ao que entrou.
    ///
    /// É o teste que vale mais nesta fase, e não é sobre a GPU: é sobre os 46
    /// valores de `Ajustes::default`. Um só deles fora do neutro faz toda foto
    /// abrir alterada — sem erro, sem aviso, e parecendo decisão de cor de quem
    /// escreveu o shader.
    #[test]
    fn o_neutro_devolve_o_pixel_intacto() {
        let mut motor = motor_pronto();
        let entrada = cinza(16, 100);
        let saida = revelar_e_colher(&mut motor, entrada.clone(), Ajustes::default());

        assert_eq!(
            saida.as_slice(),
            entrada.as_slice(),
            "algum campo de `Ajustes::default` não é neutro"
        );
    }

    /// 🔑 **A leitura de volta acerta a linha com e sem enchimento.** Com 64 px
    /// de largura a linha já tem 256 bytes e a cópia é uma só; com 65 cada
    /// linha vem alinhada e é copiada à parte. Cada linha tem o seu nível: uma
    /// linha trocada ou deslocada aparece como diferença.
    #[test]
    fn a_leitura_de_volta_acerta_as_linhas_com_e_sem_enchimento() {
        let mut motor = motor_pronto();
        for largura in [64u32, 65] {
            let altura = 5u32;
            let entrada: Arc<Vec<u8>> = Arc::new(
                (0..altura)
                    .flat_map(|y| {
                        let v = (40 + y * 30) as u8;
                        std::iter::repeat_n([v, v, v, 255], largura as usize).flatten()
                    })
                    .collect(),
            );
            let saida = motor
                .revelar(&entrada, largura, altura, &Ajustes::default())
                .expect("o motor não devolveu imagem")
                .into_rgba8();
            assert_eq!(saida.dimensions(), (largura, altura));
            assert_eq!(saida.as_raw(), entrada.as_slice(), "largura {largura}");
        }
    }

    /// A exposição atravessou: `+1` dobra o valor, como `pow(2, exposure)` manda.
    ///
    /// Prova que o caminho inteiro está de pé — textura sobe, `uniform` chega no
    /// campo certo, compute despacha, buffer volta sem o enchimento de 256 bytes
    /// por linha. Se o `Ajustes` estivesse deslocado de um campo, aqui apareceria
    /// como exposição que não faz nada.
    #[test]
    fn exposicao_de_um_ponto_dobra_o_valor() {
        let mut motor = motor_pronto();
        let saida = revelar_e_colher(
            &mut motor,
            cinza(16, 100),
            Ajustes {
                exposure: 1.0,
                ..Default::default()
            },
        );

        assert_eq!(&saida[0..4], &[200, 200, 200, 255]);
        // O último pixel também: linha final é onde o desalinhamento de 256
        // bytes apareceria primeiro.
        assert_eq!(&saida[saida.len() - 4..], &[200, 200, 200, 255]);
    }

    /// Uma amostra 16×16 desenhada para que **todo** ajuste do shader tenha onde
    /// agir: rampa de cinza de 0 a 255 (altas luzes, sombras, brancos, pretos e
    /// as quatro zonas da curva), as 8 cores do HSL saturadas, e as mesmas 8
    /// esmaecidas (`vibrance` só age onde `max_diff < 64`). Tudo em xadrez de
    /// 1px, para haver borda dura em toda parte — sem borda, nitidez e redução de
    /// ruído não teriam o que fazer.
    fn amostra() -> Arc<Vec<u8>> {
        const CORES: [[u8; 3]; 8] = [
            [220, 40, 40],
            [230, 140, 30],
            [230, 220, 40],
            [40, 200, 60],
            [40, 210, 200],
            [50, 80, 220],
            [140, 50, 210],
            [220, 50, 180],
        ];
        let mut pixels = Vec::with_capacity(16 * 16 * 4);
        for y in 0u32..16 {
            for x in 0u32..16 {
                let cor = match y {
                    // Rampa de cinza, com um degrau por coluna.
                    0..=3 => [(x * 17) as u8; 3],
                    // As 8 cores, uma por linha, em xadrez com cinza médio.
                    4..=11 if (x + y) % 2 == 0 => CORES[(y - 4) as usize],
                    4..=11 => [128, 128, 128],
                    // As mesmas, puxadas para perto do cinza.
                    _ if (x + y) % 2 == 0 => {
                        let base = CORES[(y - 12) as usize];
                        [
                            (128 + (base[0] as i32 - 128) / 4) as u8,
                            (128 + (base[1] as i32 - 128) / 4) as u8,
                            (128 + (base[2] as i32 - 128) / 4) as u8,
                        ]
                    }
                    _ => [128, 128, 128],
                };
                pixels.extend_from_slice(&[cor[0], cor[1], cor[2], 255]);
            }
        }
        Arc::new(pixels)
    }

    /// Escreve **por posição**, e não por nome: é assim que o `uniform` chega à
    /// GPU, e é a única forma de perguntar "o que o shader faz com o campo *n*"
    /// sem depender de qual nome o Rust deu a ele.
    fn com_campos(alterados: &[(usize, f32)]) -> Ajustes {
        let mut campos = Ajustes::default().como_vetor();
        for (indice, valor) in alterados {
            campos[*indice] = *valor;
        }
        Ajustes::de_vetor(&campos).expect("a quantidade certa de campos")
    }

    fn com_campo(indice: usize, valor: f32) -> Ajustes {
        com_campos(&[(indice, valor)])
    }

    /// Soma das diferenças entre vizinhos horizontais.
    ///
    /// Cai quando a imagem borra, sobe quando ela é afiada — é o que separa
    /// "mudou alguma coisa" de "virou exatamente o ajuste do vizinho".
    fn contraste_local(pixels: &[u8]) -> u64 {
        let mut soma = 0u64;
        for y in 0..16usize {
            for x in 1..16usize {
                for canal in 0..3usize {
                    let atual = pixels[(y * 16 + x) * 4 + canal] as i32;
                    let anterior = pixels[(y * 16 + x - 1) * 4 + canal] as i32;
                    soma += atual.abs_diff(anterior) as u64;
                }
            }
        }
        soma
    }

    /// Os 23 primeiros ajustes e os 4 de Detalhe mudam a foto.
    ///
    /// ✅ **O Detalhe é o que o alinhamento de 17/ago devolveu**: `nr_luminance`,
    /// `nr_color` e `sharpen_amount` sempre tiveram código no corpo do shader —
    /// o que faltava era chegarem lá. Eram quatro sliders que arrastavam,
    /// mostravam número e não moviam um pixel.
    ///
    /// ⚠️ **`sharpen_radius` só conta com `sharpen_amount` junto**: raio sozinho
    /// nunca mudaria nada (`do_sharpen` é `amount > 0.0`), e o teste passaria por
    /// engano ao afirmar o contrário.
    #[test]
    fn o_basico_e_o_detalhe_chegam_ao_shader() {
        let mut motor = motor_pronto();
        let entrada = amostra();
        let neutro = revelar_e_colher(&mut motor, entrada.clone(), Ajustes::default());

        for (i, nome) in Ajustes::NOMES.iter().enumerate().take(23) {
            let saida = revelar_e_colher(&mut motor, entrada.clone(), com_campo(i, 60.0));
            assert_ne!(
                saida, neutro,
                "`{nome}` (campo {i}) devia chegar ao shader e não mudou nada"
            );
        }

        let detalhe: [(&str, &[(usize, f32)]); 3] = [
            ("Ruído (luminância)", &[(42, 60.0)]),
            ("Ruído (cor)", &[(43, 60.0)]),
            ("Nitidez (com raio)", &[(44, 80.0), (45, 2.0)]),
        ];
        for (rotulo, campos) in detalhe {
            let saida = revelar_e_colher(&mut motor, entrada.clone(), com_campos(campos));
            assert_ne!(saida, neutro, "Detalhe — `{rotulo}` não fez efeito nenhum");
        }
    }

    /// A curva por ponto age, é monótona, e no neutro devolve a foto intacta.
    ///
    /// # As três coisas que ela precisa provar
    ///
    /// 🚨 **1. Que age.** Era o maior buraco da importação de presets — 321 de
    /// 400 comerciais usam curva por ponto —, e um campo que chega ao `uniform`
    /// sem código que o leia já aconteceu aqui (17/ago/2026, os 46 campos).
    ///
    /// 🚨 **2. Que não inverte nem oscila.** É o defeito clássico de curva de
    /// tom: spline cúbica comum passa por fora dos pontos, e dois nós quase no
    /// mesmo nível fazem a interpolação subir acima dos dois e voltar — uma
    /// faixa clara atravessando um degradê liso. Por isso a interpolação é
    /// Hermite monótono (Fritsch–Carlson), e por isso este teste varre os 256
    /// níveis com uma curva feita de propósito para oscilar.
    ///
    /// 🚨 **3. Que o neutro é a identidade.** A curva neutra não é zero: é a
    /// reta `y = x`. Se ela fosse zero, toda revelação gravada antes de
    /// 2026-09-12 abriria preta — o `serde(default)` completa o campo ausente, e
    /// o que ele completa tem de ser "sem curva".
    #[test]
    fn a_curva_por_ponto_age_e_nunca_inverte() {
        let mut motor = motor_pronto();
        let posicao = |nome: &str| {
            Ajustes::NOMES
                .iter()
                .position(|n| *n == nome)
                .unwrap_or_else(|| panic!("`{nome}` não está em NOMES"))
        };

        // 3. O neutro devolve a rampa intacta.
        let rampa = rampa();
        let neutro = revelar_e_colher(&mut motor, rampa.clone(), Ajustes::default());
        for (i, pixel) in neutro.as_chunks::<4>().0.iter().take(256).enumerate() {
            assert!(
                (pixel[0] as i32 - i as i32).abs() <= 1,
                "a curva neutra mexeu no nível {i}: saiu {}",
                pixel[0]
            );
        }

        // 1. Um S no mestre muda a foto — e escurece embaixo, clareia em cima.
        let s_forte = com_campos(&[
            (posicao("curva_m1"), 12.0),
            (posicao("curva_m2"), 40.0),
            (posicao("curva_m3"), 80.0),
            (posicao("curva_m5"), 180.0),
            (posicao("curva_m6"), 215.0),
            (posicao("curva_m7"), 240.0),
        ]);
        let curvada = revelar_e_colher(&mut motor, rampa.clone(), s_forte);
        assert_ne!(curvada, neutro, "a curva por ponto não fez efeito nenhum");
        assert!(
            curvada[64 * 4] < neutro[64 * 4],
            "o S devia escurecer o quarto de tom: {} contra {}",
            curvada[64 * 4],
            neutro[64 * 4]
        );
        assert!(
            curvada[192 * 4] > neutro[192 * 4],
            "o S devia clarear os três quartos: {} contra {}",
            curvada[192 * 4],
            neutro[192 * 4]
        );

        // 2. Monotonicidade, na curva mais hostil que cabe nos nove pontos:
        // três nós no mesmo nível seguidos de um salto — é onde a spline comum
        // sobe acima dos dois vizinhos e volta.
        let degrau = com_campos(&[
            (posicao("curva_m1"), 30.0),
            (posicao("curva_m2"), 30.0),
            (posicao("curva_m3"), 30.0),
            (posicao("curva_m4"), 220.0),
            (posicao("curva_m5"), 225.0),
            (posicao("curva_m6"), 226.0),
            (posicao("curva_m7"), 226.0),
        ]);
        let dura = revelar_e_colher(&mut motor, rampa.clone(), degrau);
        let mut anterior = -1i32;
        for (i, pixel) in dura.as_chunks::<4>().0.iter().take(256).enumerate() {
            let v = pixel[0] as i32;
            assert!(
                v >= anterior - 1,
                "a curva inverteu no nível {i}: {v} depois de {anterior}"
            );
            anterior = v;
        }

        // E o canal sozinho: um preset de filme levanta o preto **só no azul**.
        let so_o_azul = com_campo(posicao("curva_b0"), 40.0);
        let azulada = revelar_e_colher(&mut motor, rampa.clone(), so_o_azul);
        assert!(
            azulada[2] > neutro[2] && azulada[0] == neutro[0],
            "o levantamento do azul devia tocar só o azul: {:?} contra {:?}",
            &azulada[0..3],
            &neutro[0..3]
        );
    }

    /// Os 21 controles de 2026-09-12 chegam ao shader **e fazem efeito**.
    ///
    /// # Por que este teste, e por que assim
    ///
    /// 🚨 **"Chegar" e "ser aplicado" já foram duas coisas diferentes aqui.** Em
    /// 17/ago/2026 os 46 campos chegavam ao `uniform` e o corpo do shader não
    /// mencionava matiz, luminância nem lente em lugar nenhum — os controles
    /// existiam na tela, o operador os movia, e a foto não mudava. O teste de
    /// paridade de nomes (`o_wgsl_declara_os_mesmos_campos_na_mesma_ordem`)
    /// passa nessa situação: ele confere o contrato, não o efeito.
    ///
    /// Estes 21 entraram porque o operador do estúdio disse que não conseguia
    /// reproduzir os estilos que tem no Lightroom e no darktable. Cada um só
    /// vale se mudar o pixel — e é isso que se cobra aqui, um por um.
    ///
    /// ⚠️ **A amostra é colorida de propósito.** Calibração, mixer P&B e
    /// tonalização por faixa são todos função do **matiz**: num cinza chapado
    /// os três não teriam o que fazer, e o teste passaria verde sobre um shader
    /// vazio.
    #[test]
    fn a_calibracao_o_mixer_pb_e_o_color_grading_chegam_ao_shader() {
        let mut motor = motor_pronto();
        let entrada = amostra();
        let neutro = revelar_e_colher(&mut motor, entrada.clone(), Ajustes::default());

        let posicao = |nome: &str| {
            Ajustes::NOMES
                .iter()
                .position(|n| *n == nome)
                .unwrap_or_else(|| panic!("`{nome}` não está em NOMES"))
        };

        // 🔑 Cada caso leva o **par** que o controle precisa para agir. Matiz
        // sem saturação não pinta nada (a tonalização multiplica um pelo
        // outro), e o mixer não existe com a foto colorida — exatamente como no
        // Lightroom, onde o mixer só aparece depois do B&W.
        let casos: &[(&str, &[(&str, f32)])] = &[
            ("Calibração — matiz do vermelho", &[("calib_red_hue", 60.0)]),
            (
                "Calibração — saturação do vermelho",
                &[("calib_red_sat", 80.0)],
            ),
            ("Calibração — matiz do verde", &[("calib_green_hue", 60.0)]),
            (
                "Calibração — saturação do verde",
                &[("calib_green_sat", 80.0)],
            ),
            ("Calibração — matiz do azul", &[("calib_blue_hue", 60.0)]),
            (
                "Calibração — saturação do azul",
                &[("calib_blue_sat", 80.0)],
            ),
            (
                "Calibração — matiz das sombras",
                &[("calib_shadow_tint", 80.0)],
            ),
            (
                "Color Grading — tons médios",
                &[("split_midtone_hue", 40.0), ("split_midtone_sat", 80.0)],
            ),
            (
                "Color Grading — global",
                &[("split_global_hue", 200.0), ("split_global_sat", 80.0)],
            ),
            (
                "Color Grading — a mistura muda a largura das faixas",
                &[
                    ("split_shadow_hue", 30.0),
                    ("split_shadow_sat", 80.0),
                    ("split_highlight_hue", 210.0),
                    ("split_highlight_sat", 80.0),
                    ("split_blending", 0.0),
                ],
            ),
            (
                "Mixer P&B — vermelho",
                &[("bw_ativo", 1.0), ("bw_red", 80.0)],
            ),
            (
                "Mixer P&B — laranja",
                &[("bw_ativo", 1.0), ("bw_orange", 80.0)],
            ),
            (
                "Mixer P&B — amarelo",
                &[("bw_ativo", 1.0), ("bw_yellow", 80.0)],
            ),
            (
                "Mixer P&B — verde",
                &[("bw_ativo", 1.0), ("bw_green", 80.0)],
            ),
            ("Mixer P&B — água", &[("bw_ativo", 1.0), ("bw_aqua", 80.0)]),
            ("Mixer P&B — azul", &[("bw_ativo", 1.0), ("bw_blue", 80.0)]),
            (
                "Mixer P&B — roxo",
                &[("bw_ativo", 1.0), ("bw_purple", 80.0)],
            ),
            (
                "Mixer P&B — magenta",
                &[("bw_ativo", 1.0), ("bw_magenta", 80.0)],
            ),
        ];

        for (rotulo, campos) in casos {
            let indices: Vec<(usize, f32)> = campos.iter().map(|(n, v)| (posicao(n), *v)).collect();
            let saida = revelar_e_colher(&mut motor, entrada.clone(), com_campos(&indices));
            assert_ne!(
                saida, neutro,
                "`{rotulo}` devia chegar ao shader e não mudou nada"
            );
        }

        // 🚨 **O mixer desligado não pode fazer nada**, como no Lightroom: os
        // oito sliders existem, o preset os traz, e sem o B&W ligado eles
        // dormem. Sem esta linha, um preset de cor com `GrayMixer` dentro
        // dessaturaria a foto sem ninguém ter pedido.
        let so_os_sliders = com_campos(&[(posicao("bw_red"), 100.0), (posicao("bw_blue"), -100.0)]);
        assert_eq!(
            revelar_e_colher(&mut motor, entrada.clone(), so_os_sliders),
            neutro,
            "o mixer P&B agiu com `bw_ativo` em zero"
        );

        // 🚨 **E a mistura no neutro (50) tem de devolver a foto de antes.** O
        // valor fixo que estava no shader era 0,35 de meia-largura, e é nele
        // que `0,10 + 0,50 · 0,5` cai: se esta conta mudar, toda revelação já
        // gravada com tonalização sai diferente da que o operador salvou.
        let tonalizada = [
            (posicao("split_shadow_hue"), 30.0),
            (posicao("split_shadow_sat"), 80.0),
        ];
        let com_neutro_explicito = com_campos(&[
            tonalizada[0],
            tonalizada[1],
            (posicao("split_blending"), 50.0),
        ]);
        assert_eq!(
            revelar_e_colher(&mut motor, entrada.clone(), com_campos(&tonalizada)),
            revelar_e_colher(&mut motor, entrada.clone(), com_neutro_explicito),
            "a mistura neutra devia ser a largura de antes"
        );
    }

    /// 🎞️ **No P&B a Saturação, a Vibração e o HSL guardam o valor e não agem**
    /// — e o mixer age, mesmo com a saturação em −100.
    ///
    /// 🚨 Até 2026-10-01 todo preset P&B importado do Lightroom chegava com
    /// `bw_ativo = 1` **e** `saturation = -1`. O passo 9 tirava a cor antes do
    /// mixer, e os oito sliders da Mistura de preto e branco não mudavam pixel
    /// nenhum — "o maior problema dos presets LRs", nas palavras do dono.
    #[test]
    fn no_pb_o_mixer_age_e_a_cor_nao() {
        let mut motor = motor_pronto();
        let entrada = amostra();
        let posicao = |nome: &str| Ajustes::NOMES.iter().position(|n| *n == nome).unwrap();
        let mut pb = |extra: &[(&str, f32)]| {
            let mut campos = vec![(posicao("bw_ativo"), 1.0)];
            campos.extend(extra.iter().map(|(n, v)| (posicao(n), *v)));
            revelar_e_colher(&mut motor, entrada.clone(), com_campos(&campos))
        };
        let so_pb = pb(&[]);

        let misturada = pb(&[("saturation", -1.0), ("bw_blue", -80.0), ("bw_red", 60.0)]);
        let sem_mistura = pb(&[("saturation", -1.0)]);
        assert_ne!(
            misturada, sem_mistura,
            "com a saturação em −100 o mixer tem de continuar agindo"
        );
        for (rotulo, campo, valor) in [
            ("Saturação", "saturation", -1.0),
            ("Saturação", "saturation", 0.6),
            ("Vibração", "vibrance", 0.5),
            ("HSL / cor", "hsl_blue_sat", -80.0),
            ("HSL / luminância", "hsl_red_lum", 70.0),
            ("HSL / matiz", "hsl_green_hue", 90.0),
        ] {
            let saida = pb(&[(campo, valor)]);
            assert_eq!(saida, so_pb, "`{rotulo}` agiu numa foto em P&B");
        }
    }

    /// 🚨 **O neutro devolve a foto intacta — numa imagem com detalhe.**
    ///
    /// Existe porque `o_neutro_devolve_o_pixel_intacto` **não consegue** ver o
    /// defeito que este vê: ele usa cinza chapado, e interpolar dois pixels
    /// iguais devolve o mesmo valor. Um erro de meio pixel na reamostragem passa
    /// por ele sem tocar em nada.
    ///
    /// Descoberto quebrando de propósito, ao ligar a distorção de lente: um
    /// deslocamento na `amostrar` deixou os 13 testes passando. A `amostra` tem
    /// xadrez de 1px, onde meio pixel de erro vira borrão imediato.
    #[test]
    fn o_neutro_nao_reamostra_uma_imagem_com_detalhe() {
        let mut motor = motor_pronto();
        let entrada = amostra();
        let saida = revelar_e_colher(&mut motor, entrada.clone(), Ajustes::default());

        assert_eq!(
            saida.as_slice(),
            entrada.as_slice(),
            "o neutro moveu pixel — a leitura bilinear deixou de ser exata no inteiro"
        );
    }

    /// 🚨 **Altas luzes, sombras, brancos e pretos não invertem nem dão degrau.**
    ///
    /// É o teste do defeito de 06/09: os quatro eram `if` sobre a luminância com
    /// um fator só por região, e o dono viu o estrago numa foto de estúdio — o
    /// branco das janelas manchado, contorno duro em volta delas. Duas medidas,
    /// sobre a rampa de 256 níveis:
    ///
    ///   - **Inversão**: um nível de entrada maior nunca pode sair menor. Era o
    ///     que fazia \"brancos\" em -100 zerar o pixel de 255 e deixar o de 190
    ///     intacto.
    ///   - **Degrau**: entre dois níveis vizinhos de entrada a saída não pode
    ///     pular. Era o que punha contorno onde a luminância cruzava 128 ou 192.
    ///
    /// A folga de 4 níveis vem da matemática: a derivada de cada curva fica em
    /// 0..2, então um passo de 1 nível na entrada anda no máximo 2 na saída, e
    /// sobra 1 para o arredondamento de cada lado.
    #[test]
    fn o_tom_por_regiao_nunca_inverte_nem_da_degrau() {
        let mut motor = motor_pronto();

        // 4 a 7 é `highlights`, `shadows`, `whites`, `blacks`.
        let mut casos: Vec<(String, Ajustes)> = Vec::new();
        for (i, nome) in Ajustes::NOMES.iter().enumerate().take(8).skip(4) {
            for valor in [-100.0, -60.0, 60.0, 100.0] {
                casos.push((format!("{nome} em {valor}"), com_campo(i, valor)));
            }
        }
        // 🔑 Os quatro juntos, e nos sinais que se opõem: é a combinação em que
        // somar os deltas em vez de compor as curvas volta a inverter.
        casos.push((
            "os quatro opostos".into(),
            com_campos(&[(4, -100.0), (5, -100.0), (6, 100.0), (7, 100.0)]),
        ));
        casos.push((
            "os quatro opostos, ao contrário".into(),
            com_campos(&[(4, 100.0), (5, 100.0), (6, -100.0), (7, -100.0)]),
        ));

        for (rotulo, ajustes) in casos {
            let saida = revelar_e_colher(&mut motor, rampa(), ajustes);
            let nivel = |entrada: usize| saida[entrada * 4] as i32;

            for entrada in 1..256usize {
                let (antes, agora) = (nivel(entrada - 1), nivel(entrada));
                assert!(
                    agora >= antes,
                    "{rotulo}: a entrada {entrada} saiu em {agora}, ABAIXO do nível \
                     {antes} que a entrada {} devolveu — isso é a inversão que mancha",
                    entrada - 1
                );
                assert!(
                    agora - antes <= 4,
                    "{rotulo}: de {} para {entrada} a saída pulou de {antes} para {agora} — \
                     esse degrau vira contorno duro na foto",
                    entrada - 1
                );
            }
        }
    }

    /// ✅ **Cada um dos quatro age na sua ponta da escala.**
    ///
    /// Sem isto, a correção do degrau passaria com os quatro virando controle
    /// global de brilho — contínuo, monotônico e errado. A medida é a ponta
    /// oposta: \"sombras\" tem de levantar o cinza 32 e quase não tocar o 240.
    #[test]
    fn cada_ajuste_de_tom_age_na_sua_ponta() {
        let mut motor = motor_pronto();
        let nivel = |saida: &[u8], entrada: usize| saida[entrada * 4] as i32;

        let sombras = revelar_e_colher(&mut motor, rampa(), com_campo(5, 100.0));
        assert!(
            nivel(&sombras, 32) > 32 + 15,
            "sombras +100 mal levantou o nível 32: saiu {}",
            nivel(&sombras, 32)
        );
        assert!(
            (nivel(&sombras, 240) - 240).abs() <= 5,
            "sombras +100 mexeu no nível 240 ({}) — isso é brilho, não sombra",
            nivel(&sombras, 240)
        );

        let brancos = revelar_e_colher(&mut motor, rampa(), com_campo(6, -100.0));
        assert!(
            nivel(&brancos, 240) < 240 - 15,
            "brancos -100 mal baixou o nível 240: saiu {}",
            nivel(&brancos, 240)
        );
        assert!(
            (nivel(&brancos, 32) - 32).abs() <= 5,
            "brancos -100 mexeu no nível 32 ({}) — a faixa dele é o topo",
            nivel(&brancos, 32)
        );
    }

    /// ✅ **As quatro zonas da curva de tons movem a foto, cada uma na sua.**
    ///
    /// A prova de que cada uma respeita a própria faixa é feita sobre cinzas de
    /// níveis diferentes: a zona das sombras (centro 0,125) tem de mexer num
    /// cinza escuro e deixar um claro em paz.
    #[test]
    fn cada_zona_da_curva_de_tons_mexe_na_sua_faixa() {
        let mut motor = motor_pronto();

        let escuro = cinza(16, 32); // ~0,125
        let claro = cinza(16, 223); // ~0,875

        let com_sombras = Ajustes {
            tone_curve_shadows: 60.0,
            ..Default::default()
        };
        let com_altas = Ajustes {
            tone_curve_highlights: 60.0,
            ..Default::default()
        };

        let escuro_neutro = revelar_e_colher(&mut motor, escuro.clone(), Ajustes::default());
        let claro_neutro = revelar_e_colher(&mut motor, claro.clone(), Ajustes::default());

        let escuro_com_sombras = revelar_e_colher(&mut motor, escuro.clone(), com_sombras);
        assert_ne!(
            escuro_com_sombras, escuro_neutro,
            "a zona das sombras não alcançou um cinza de nível 32"
        );

        let claro_com_sombras = revelar_e_colher(&mut motor, claro.clone(), com_sombras);
        assert_eq!(
            claro_com_sombras, claro_neutro,
            "a zona das sombras alcançou um cinza de nível 223 — a faixa dela vazou"
        );

        let claro_com_altas = revelar_e_colher(&mut motor, claro, com_altas);
        assert_ne!(
            claro_com_altas, claro_neutro,
            "a zona das altas luzes não alcançou um cinza de nível 223"
        );

        let escuro_com_altas = revelar_e_colher(&mut motor, escuro, com_altas);
        assert_eq!(
            escuro_com_altas, escuro_neutro,
            "a zona das altas luzes alcançou um cinza de nível 32"
        );
    }

    /// ✅ **Os 3 controles de Lente movem a foto.**
    ///
    /// ⚠️ **A vinheta é testada com o meio junto**, e a distorção sozinha: o meio
    /// da vinheta não faz nada sem a intensidade, e um teste que o afirmasse
    /// passaria por engano.
    #[test]
    fn a_lente_move_a_foto() {
        let mut motor = motor_pronto();
        let entrada = amostra();
        let neutro = revelar_e_colher(&mut motor, entrada.clone(), Ajustes::default());

        let distorcida = revelar_e_colher(&mut motor, entrada.clone(), com_campo(39, 60.0));
        assert_ne!(distorcida, neutro, "Lente — a distorção não moveu nada");

        let vinheta = revelar_e_colher(&mut motor, entrada, com_campos(&[(40, -80.0), (41, 30.0)]));
        assert_ne!(vinheta, neutro, "Lente — a vinheta não moveu nada");
    }

    /// ✅ **Os 22 controles do Lightroom de 2026-09-30 movem a foto** — cada
    /// um com o que ele precisa ligado junto (o Detalhe da nitidez não age sem
    /// nitidez, a forma da vinheta não age sem vinheta).
    ///
    /// E o neutro de cada um é o comportamento de antes: com os 22 no neutro e
    /// a nitidez, o ruído, a vinheta e o grão ligados, a foto sai bit a bit a
    /// mesma que sai sem os campos novos no JSON.
    #[test]
    fn os_controles_do_lightroom_chegam_ao_shader() {
        let mut motor = motor_pronto();
        let entrada = amostra();
        let base: &[(&str, f32)] = &[
            ("sharpen_amount", 60.0),
            ("nr_luminance", 60.0),
            ("nr_color", 60.0),
            ("pcv_amount", -80.0),
            ("grain_amount", 80.0),
            ("split_shadow_sat", 40.0),
            ("tone_curve_darks", 60.0),
            ("tone_curve_lights", -60.0),
        ];
        let posicao = |nome: &str| {
            Ajustes::NOMES
                .iter()
                .position(|n| *n == nome)
                .unwrap_or_else(|| panic!("`{nome}` não está em NOMES"))
        };
        let montar = |extra: &[(&str, f32)]| {
            let campos: Vec<(usize, f32)> = base
                .iter()
                .chain(extra)
                .map(|(n, v)| (posicao(n), *v))
                .collect();
            com_campos(&campos)
        };
        let referencia = revelar_e_colher(&mut motor, entrada.clone(), montar(&[]));

        let casos: &[(&str, f32)] = &[
            ("texture", 80.0),
            ("dehaze", 80.0),
            ("dehaze", -80.0),
            ("tone_curve_split_shadows", 10.0),
            ("tone_curve_split_midtones", 70.0),
            ("tone_curve_split_highlights", 90.0),
            ("split_shadow_lum", -60.0),
            ("split_midtone_lum", 60.0),
            ("split_highlight_lum", -60.0),
            ("split_global_lum", 40.0),
            ("sharpen_detail", 0.0),
            ("sharpen_detail", 100.0),
            ("sharpen_masking", 100.0),
            ("nr_luminance_detail", 100.0),
            ("nr_luminance_contrast", 100.0),
            ("nr_color_detail", 0.0),
            ("nr_color_smoothness", 100.0),
            ("pcv_amount", 80.0),
            ("pcv_style", 1.0),
            ("pcv_style", 2.0),
            ("pcv_midpoint", 0.0),
            // Numa foto quadrada o círculo (+100) é a própria elipse: o −100 é
            // o caso que se distingue.
            ("pcv_roundness", -100.0),
            ("pcv_feather", 0.0),
            ("pcv_highlights", 100.0),
            ("grain_roughness", 0.0),
            ("grain_roughness", 100.0),
        ];
        let mut vistos = std::collections::HashSet::new();
        for (nome, valor) in casos {
            vistos.insert(*nome);
            let saida = revelar_e_colher(&mut motor, entrada.clone(), montar(&[(nome, *valor)]));
            assert!(saida != referencia, "`{nome}` em {valor} não mudou nada");
        }
        // A Claridade, que já existia, agora é contraste local: numa foto sem
        // cor ela tem de mover — a de antes era uma saturação.
        let cinzas = amostra_sem_cor();
        let sem = revelar_e_colher(&mut motor, cinzas.clone(), Ajustes::default());
        let com = revelar_e_colher(
            &mut motor,
            cinzas,
            Ajustes {
                clarity: 0.8,
                ..Default::default()
            },
        );
        assert!(com != sem, "a Claridade não mexeu numa foto sem cor");

        // Até a aspereza do grão: o `processo` que vem depois não é controle,
        // e sozinho (tudo no neutro) não muda nada de propósito — ver
        // `o_processo_1_no_neutro_nao_muda_nada`.
        let novos = &Ajustes::NOMES[posicao("texture")..=posicao("grain_roughness")];
        assert_eq!(novos.len(), 22);
        for nome in novos {
            assert!(vistos.contains(nome), "`{nome}` ficou sem caso no teste");
        }
    }

    /// 🔑 **Ligar o processo 1 numa foto intocada não muda nada.** O zero de
    /// cada slider nas tabelas é a identidade exata, e cada bloco do processo 1
    /// só roda com o slider fora do neutro.
    #[test]
    fn o_processo_1_no_neutro_nao_muda_nada() {
        let mut motor = motor_pronto();
        let antes = revelar_e_colher(&mut motor, amostra(), Ajustes::default());
        let depois = revelar_e_colher(
            &mut motor,
            amostra(),
            Ajustes {
                processo: 1.0,
                ..Default::default()
            },
        );
        assert_eq!(antes, depois);
    }

    /// O cinza do pixel `i` da rampa revelada.
    fn nivel(saida: &[u8], i: usize) -> u8 {
        saida[i * 4 + 1]
    }

    /// 🚨 **O Contraste do Lightroom guarda o preto e o branco** (régua de
    /// 1/out/2026). No processo 0 o Contraste −100 é a reta de inclinação zero:
    /// a foto inteira vira cinza 128. No Lightroom, −100 ainda vai de 0 a 255 e
    /// leva o 64 a 89.
    #[test]
    fn o_contraste_do_processo_1_guarda_o_preto_e_o_branco() {
        let mut motor = motor_pronto();
        let menos_cem = |processo| Ajustes {
            contrast: 0.0,
            processo,
            ..Default::default()
        };
        let antigo = revelar_e_colher(&mut motor, rampa(), menos_cem(0.0));
        assert_eq!(
            (nivel(&antigo, 0), nivel(&antigo, 255)),
            (128, 128),
            "o processo 0 continua o de antes"
        );
        let novo = revelar_e_colher(&mut motor, rampa(), menos_cem(1.0));
        assert!(nivel(&novo, 0) <= 3, "o preto foi a {}", nivel(&novo, 0));
        assert!(
            nivel(&novo, 255) >= 252,
            "o branco foi a {}",
            nivel(&novo, 255)
        );
        assert!(
            (83..=95).contains(&nivel(&novo, 64)),
            "o Lightroom leva o 64 a 89; saiu {}",
            nivel(&novo, 64)
        );
    }

    /// A Exposição +1 do Lightroom tem ombro: 128 vai a 181 e o branco não
    /// estoura o que está abaixo dele. A de antes multiplicava o valor sRGB por
    /// 2 e levava tudo acima de 128 a 255.
    #[test]
    fn a_exposicao_do_processo_1_tem_ombro() {
        let mut motor = motor_pronto();
        let saida = revelar_e_colher(
            &mut motor,
            rampa(),
            Ajustes {
                exposure: 1.0,
                processo: 1.0,
                ..Default::default()
            },
        );
        assert!(
            (176..=186).contains(&nivel(&saida, 128)),
            "128 foi a {}",
            nivel(&saida, 128)
        );
        assert!(
            (222..=236).contains(&nivel(&saida, 192)),
            "192 foi a {}",
            nivel(&saida, 192)
        );
        assert!(nivel(&saida, 255) >= 252);
    }

    /// Os Pretos −100 do Lightroom afundam o escuro de verdade: o 64 vai a ~5.
    /// O de antes levava o 64 só até 52.
    #[test]
    fn os_pretos_do_processo_1_afundam_o_escuro() {
        let mut motor = motor_pronto();
        let saida = revelar_e_colher(
            &mut motor,
            rampa(),
            Ajustes {
                blacks: -100.0,
                processo: 1.0,
                ..Default::default()
            },
        );
        assert!(nivel(&saida, 64) <= 12, "64 foi a {}", nivel(&saida, 64));
        assert!(nivel(&saida, 0) == 0 && nivel(&saida, 255) >= 252);
    }

    /// 🚨 **A vinheta do Lightroom começa perto do centro e é forte no canto**
    /// (régua de 1/out/2026, foto cinza 128): com −61, ponto médio 50 e difusão
    /// 50, o canto vai a 29 e o meio da borda a 66; o centro fica intacto. A de
    /// antes ia a 82 no canto e não tocava o meio da borda.
    #[test]
    fn a_vinheta_do_processo_1_e_a_do_lightroom() {
        let mut motor = motor_pronto();
        let lado = 64u32;
        let entrada = cinza(lado, 128);
        let saida = motor
            .revelar(
                &entrada,
                lado,
                lado,
                &Ajustes {
                    pcv_amount: -61.0,
                    pcv_midpoint: 50.0,
                    pcv_feather: 50.0,
                    processo: 1.0,
                    ..Default::default()
                },
            )
            .expect("o motor não devolveu imagem")
            .into_rgba8();
        let em = |x: u32, y: u32| saida.get_pixel(x, y)[1];
        assert!(
            em(lado / 2, lado / 2) >= 126,
            "o centro foi a {}",
            em(lado / 2, lado / 2)
        );
        assert!(
            em(0, 0) <= 40,
            "o canto foi a {} (o Lightroom: 29)",
            em(0, 0)
        );
        let borda = em(0, lado / 2);
        assert!(
            (55..=82).contains(&borda),
            "o meio da borda foi a {borda} (o Lightroom: 66)"
        );
    }

    /// 🚨 **O balanço do Lightroom esquenta subindo o vermelho e o verde**
    /// (régua de 1/out/2026, cinza 128 num JPEG): Temperatura +30 dá 176/156/123.
    /// O de antes, `r += t·10; b −= t·10`, dava 158/129/99 — trocava vermelho
    /// por azul e escurecia a foto.
    #[test]
    fn o_balanco_do_processo_1_e_o_do_lightroom() {
        let mut motor = motor_pronto();
        let saida = revelar_e_colher(
            &mut motor,
            cinza(16, 128),
            Ajustes {
                temperature: 3.0,
                processo: 1.0,
                ..Default::default()
            },
        );
        let (r, g, b) = (saida[0] as i32, saida[1] as i32, saida[2] as i32);
        for (rotulo, valor, lr) in [("R", r, 176), ("G", g, 156), ("B", b, 123)] {
            assert!(
                (valor - lr).abs() <= 4,
                "{rotulo} foi a {valor} (o Lightroom: {lr})"
            );
        }
    }

    /// A Vibração −100 do processo 1 tira cor sem trocar de matiz: o laranja
    /// continua laranja, só mais apagado — o de antes (`1 + v·2`, só nas cores
    /// apagadas) passava do cinza e invertia a cor. E o cinza fica cinza.
    #[test]
    fn a_vibracao_do_processo_1_apaga_sem_inverter() {
        let mut motor = motor_pronto();
        let cor = |rgb: [u8; 3]| -> Arc<Vec<u8>> {
            Arc::new(
                std::iter::repeat_n([rgb[0], rgb[1], rgb[2], 255], 256)
                    .flatten()
                    .collect(),
            )
        };
        let vibracao = Ajustes {
            vibrance: -1.0,
            processo: 1.0,
            ..Default::default()
        };
        let s = revelar_e_colher(&mut motor, cor([200, 120, 60]), vibracao);
        let (r, g, b) = (s[0] as i32, s[1] as i32, s[2] as i32);
        assert!(r > g && g > b, "o laranja virou {r}/{g}/{b}");
        assert!(r - b < 140 - 30, "o laranja não apagou: {r}/{g}/{b}");

        let s = revelar_e_colher(&mut motor, cinza(16, 128), vibracao);
        for c in &s[..3] {
            assert!((*c as i32 - 128).abs() <= 1, "o cinza mudou: {:?}", &s[..3]);
        }
    }

    /// No processo 1 a viragem vem depois da vinheta pós-corte: a borda que a
    /// vinheta branca clareia continua sépia, como no Lightroom (régua
    /// `vinheta-viragem`) — com a viragem antes, a borda ia ao branco neutro.
    #[test]
    fn no_processo_1_a_vinheta_branca_fica_dentro_da_viragem() {
        let mut motor = motor_pronto();
        let ajustes = Ajustes {
            bw_ativo: 1.0,
            split_highlight_hue: 45.0,
            split_highlight_sat: 40.0,
            pcv_amount: 40.0,
            pcv_midpoint: 0.0,
            processo: 1.0,
            ..Default::default()
        };
        let s = revelar_e_colher(&mut motor, cinza(16, 150), ajustes);
        // O canto (0, 0): clareado pela vinheta e ainda quente. (Quase no branco
        // a viragem do Lightroom some; por isso a vinheta é moderada.)
        let (r, b) = (s[0] as i32, s[2] as i32);
        assert!(r > 150, "a vinheta não clareou o canto: {:?}", &s[..3]);
        assert!(
            r - b >= 8,
            "o canto clareado perdeu a viragem: {:?}",
            &s[..3]
        );
    }

    /// No processo 1 só a cor da viragem vai para depois das vinhetas: a
    /// Luminância fica antes. Com ela depois, a borda que a vinheta +100
    /// clareia escurecia de novo com a Luminância negativa dos realces — o RF
    /// Bem Velhão (vinheta +100, realces −38) foi de ΔE 29 a 59 na `tudo-5`.
    /// Ele saiu das LRs em 2/out; a combinação continua valendo para as outras.
    #[test]
    fn no_processo_1_a_luminancia_da_viragem_nao_apaga_a_vinheta_branca() {
        let mut motor = motor_pronto();
        let so_vinheta = Ajustes {
            pcv_amount: 100.0,
            pcv_midpoint: 0.0,
            processo: 1.0,
            ..Default::default()
        };
        let com_luminancia = Ajustes {
            split_highlight_lum: -38.0,
            split_midtone_lum: -50.0,
            ..so_vinheta
        };
        let canto = revelar_e_colher(&mut motor, cinza(16, 150), so_vinheta)[0] as i32;
        let s = revelar_e_colher(&mut motor, cinza(16, 150), com_luminancia);
        assert!(
            s[0] as i32 >= canto - 12,
            "a Luminância apagou o canto que a vinheta clareou: {} contra {canto}",
            s[0]
        );
    }

    /// A amostra em cinzas: as mesmas manchas, sem cor nenhuma.
    fn amostra_sem_cor() -> Arc<Vec<u8>> {
        Arc::new(
            amostra()
                .chunks(4)
                .flat_map(|p| {
                    let y = ((p[0] as u32 + p[1] as u32 + p[2] as u32) / 3) as u8;
                    [y, y, y, 255]
                })
                .collect(),
        )
    }

    /// 🚨 **Nenhum efeito pode manchar um preto chapado** (dono, 18/set/2026:
    /// *"alguns efeitos estão com o preto manchado de roxo na revelação, de
    /// forma aleatória"* — numa máquina que não é a de desenvolvimento).
    ///
    /// # O que o teste mede, e por que é a medida certa
    ///
    /// Uma foto de um valor só sai de um valor só: seja qual for o ajuste, e
    /// por mais que ele clareie, escureça ou **colora** o preto (a tonalização
    /// faz isso de propósito), todos os pixels têm de sair **iguais entre si**.
    /// Mancha é heterogeneidade — e é o que `NaN` e `Inf` produzem: eles não
    /// sobrevivem ao `clamp` de forma definida, e cada GPU resolve o
    /// indefinido do jeito dela. É por isso que o defeito aparece numa máquina
    /// e não na outra.
    ///
    /// ⚠️ **Cinco ajustes variam com a posição por construção** e ficam de
    /// fora: a distorção e a vinheta da lente, a vinheta pós-corte, a do
    /// darktable e o grão.
    /// Eles são espaciais — manchar o quadro é o trabalho deles.
    #[test]
    fn nenhum_efeito_mancha_um_preto_chapado() {
        let mut motor = motor_pronto();
        let preto = cinza(16, 0);

        // Os índices dos cinco que desenham no quadro, e não na cor.
        let nomes = Ajustes::NOMES;
        let espacial = |i: usize| {
            let nome = nomes[i];
            nome.starts_with("lens_")
                || nome.starts_with("grain_")
                || nome.starts_with("pcv_")
                || nome.starts_with("darktable_vignette_")
        };

        let neutro = Ajustes::default().como_vetor();
        for indice in 0..crate::ajustes::QUANTIDADE {
            if espacial(indice) {
                continue;
            }
            // Os dois extremos de cada slider, mais um valor fora da faixa: é
            // fora dela que a conta estoura, e a tela deixa chegar (a revelação
            // vem do banco, e o banco tem o que outra versão gravou).
            for valor in [-100.0, -1.0, 1.0, 100.0, 255.0] {
                if neutro[indice] == valor {
                    continue;
                }
                let saida = revelar_e_colher(&mut motor, preto.clone(), com_campo(indice, valor));
                let primeiro = &saida[..4];
                let manchado = saida
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .enumerate()
                    .find(|(_, pixel)| pixel.as_slice() != primeiro);
                assert!(
                    manchado.is_none(),
                    "'{}' em {valor} manchou o preto: o pixel {} saiu {:?}, e o primeiro {:?}",
                    nomes[indice],
                    manchado.expect("achado acima").0,
                    manchado.expect("achado acima").1,
                    primeiro,
                );
            }
        }
    }

    /// 🚨 **A vinheta escurece o canto e deixa o centro em paz.**
    ///
    /// É o que separa "vinheta" de "exposição": um fator aplicado à foto inteira
    /// também mudaria a saída, e `assert_ne!` sozinho não veria a diferença. Aqui
    /// a medida é a razão entre o canto e o centro.
    #[test]
    fn a_vinheta_escurece_o_canto_e_nao_o_centro() {
        let mut motor = motor_pronto();
        let cinza_puro = cinza(16, 200);

        let saida = revelar_e_colher(
            &mut motor,
            cinza_puro,
            Ajustes {
                lens_vignette_amount: -80.0,
                lens_vignette_midpoint: 0.0,
                ..Default::default()
            },
        );

        let em = |x: usize, y: usize| saida[(y * 16 + x) * 4] as i32;
        let centro = em(8, 8);
        let canto = em(0, 0);

        assert!(
            canto < centro - 20,
            "o canto ({canto}) tinha de estar bem mais escuro que o centro ({centro})"
        );
        assert!(
            centro >= 190,
            "o centro ({centro}) mal pode ser tocado — senão isto é exposição, não vinheta"
        );
    }

    /// ⚠️ **A vinheta positiva clareia**, e a negativa escurece — é a convenção
    /// do Lightroom, onde "Vignetting: Amount" negativo é o efeito clássico.
    #[test]
    fn o_sinal_da_vinheta_decide_a_direcao() {
        let mut motor = motor_pronto();
        let cinza_puro = cinza(16, 128);
        let canto = |saida: &[u8]| saida[0] as i32;

        let escura = revelar_e_colher(
            &mut motor,
            cinza_puro.clone(),
            Ajustes {
                lens_vignette_amount: -80.0,
                ..Default::default()
            },
        );
        let clara = revelar_e_colher(
            &mut motor,
            cinza_puro,
            Ajustes {
                lens_vignette_amount: 80.0,
                ..Default::default()
            },
        );

        assert!(canto(&escura) < 128, "vinheta negativa tem de escurecer");
        assert!(canto(&clara) > 128, "vinheta positiva tem de clarear");
    }

    /// Uma foto cinza de `largura × altura`: sem cor e sem vizinhança, o que
    /// muda nela é só a vinheta.
    fn cinza_retangular(largura: u32, altura: u32, valor: u8) -> Arc<Vec<u8>> {
        Arc::new(
            std::iter::repeat_n([valor, valor, valor, 255], (largura * altura) as usize)
                .flatten()
                .collect(),
        )
    }

    /// As três vinhetas, cada uma sozinha: a de lente, a pós-corte (a que os
    /// presets do Lightroom trazem) e a do darktable, com uma queda que não
    /// satura no meio da borda. O terceiro campo diz se a borda esquerda e a de
    /// cima caem juntas — a elipse da pós-corte e a da proporção automática do
    /// darktable seguem o quadro; a de lente mede distância em pixels e não tem
    /// isso.
    fn as_tres_vinhetas() -> [(&'static str, Ajustes, bool); 3] {
        [
            (
                "vinheta de lente",
                Ajustes {
                    lens_vignette_amount: -80.0,
                    lens_vignette_midpoint: 0.0,
                    ..Default::default()
                },
                false,
            ),
            (
                "vinheta pós-corte",
                Ajustes {
                    pcv_amount: -80.0,
                    pcv_midpoint: 0.0,
                    // Difusão inteira: a queda mais suave, como a do teste
                    // pede ("uma queda que não satura no meio da borda").
                    pcv_feather: 100.0,
                    ..Default::default()
                },
                true,
            ),
            (
                "vinheta do darktable",
                Ajustes {
                    darktable_vignette_ativo: 1.0,
                    darktable_vignette_brightness: -0.8,
                    darktable_vignette_saturation: 0.0,
                    darktable_vignette_scale: 30.0,
                    darktable_vignette_falloff_scale: 100.0,
                    darktable_vignette_autoratio: 1.0,
                    ..Default::default()
                },
                true,
            ),
        ]
    }

    /// Uma foto `largura × altura` com cor e luz variando — para a saturação da
    /// vinheta do darktable ter onde agir.
    fn degrade_colorido(largura: u32, altura: u32) -> Arc<Vec<u8>> {
        Arc::new(
            (0..altura)
                .flat_map(|y| {
                    (0..largura).flat_map(move |x| {
                        [
                            (40 + x * 180 / largura) as u8,
                            (60 + y * 150 / altura) as u8,
                            (200 - (x + y) * 120 / (largura + altura)) as u8,
                            255,
                        ]
                    })
                })
                .collect(),
        )
    }

    /// A vinheta do `RecordarFotos P&B.dtstyle`: início do decaimento 87,82,
    /// raio 45,51, brilho 0,99999, saturação 0,147, proporção automática e
    /// forma 0,48.
    fn vinheta_do_estilo_pb() -> Ajustes {
        Ajustes {
            darktable_vignette_ativo: 1.0,
            darktable_vignette_brightness: 0.99999,
            darktable_vignette_saturation: 0.147,
            darktable_vignette_scale: 87.82,
            darktable_vignette_falloff_scale: 45.51,
            darktable_vignette_autoratio: 1.0,
            darktable_vignette_shape: 0.48,
            ..Default::default()
        }
    }

    /// 🎞️ **A vinheta do darktable na GPU é a do gabarito** — a conta medida
    /// contra o `darktable-cli` (`vinheta_darktable.rs`). Nos números do estilo
    /// P&B (a borda branca), escurecendo com proporção manual e centro fora do
    /// meio, e com um recorte 3:4 (o quadro do arquivo que sai).
    #[test]
    fn a_vinheta_do_darktable_e_a_do_gabarito() {
        let mut motor = motor_pronto();
        let (l, a) = (120u32, 80u32);
        let foto = degrade_colorido(l, a);
        let escura = Ajustes {
            darktable_vignette_ativo: 1.0,
            darktable_vignette_brightness: -0.6,
            darktable_vignette_saturation: -0.4,
            darktable_vignette_scale: 40.0,
            darktable_vignette_falloff_scale: 130.0,
            darktable_vignette_center_x: 0.3,
            darktable_vignette_center_y: -0.2,
            darktable_vignette_whratio: 1.4,
            darktable_vignette_shape: 2.5,
            // A matização de 8 bits: o cosseno e o sorteio do `tea.h`.
            darktable_vignette_dithering: 1.0,
            ..Default::default()
        };
        let cortes = [
            ("sem corte", Corte::inteiro()),
            (
                "3:4",
                Corte::novo(0.25, 0.0, 0.5, 1.0, 0, 0.0, false, false),
            ),
        ];
        for (rotulo, ajustes) in [("estilo P&B", vinheta_do_estilo_pb()), ("escura", escura)] {
            for (caso, corte) in &cortes {
                motor.definir_corte(corte);
                let revelada = motor
                    .revelar(&foto, l, a, &ajustes)
                    .expect("o motor não devolveu imagem")
                    .into_rgba8();
                let mut gabarito: Vec<[f32; 3]> = foto
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|p| [p[0] as f32, p[1] as f32, p[2] as f32])
                    .collect();
                crate::vinheta_darktable::aplicar(
                    &mut gabarito,
                    l as usize,
                    a as usize,
                    &ajustes,
                    &corte.quadro(l, a),
                );
                let mut pior = (0.0f32, (0, 0));
                for (i, (p, g)) in revelada.pixels().zip(&gabarito).enumerate() {
                    for (c, esperado) in g.iter().enumerate() {
                        let d = (p.0[c] as f32 - esperado.clamp(0.0, 255.0).round()).abs();
                        if d > pior.0 {
                            pior = (d, (i as u32 % l, i as u32 / l));
                        }
                    }
                }
                assert!(
                    pior.0 <= 1.0,
                    "{rotulo}, {caso}: em {:?} a GPU difere {} níveis do gabarito",
                    pior.1,
                    pior.0
                );
            }
        }
        motor.definir_corte(&Corte::inteiro());
    }

    /// Com o módulo desligado a vinheta do darktable não age, por mais que
    /// brilho, escala, centro e forma tenham mudado.
    #[test]
    fn a_vinheta_do_darktable_no_zero_nao_muda_nada() {
        let mut motor = motor_pronto();
        let foto = degrade_colorido(40, 30);
        let neutra = motor
            .revelar(&foto, 40, 30, &Ajustes::default())
            .expect("o motor não devolveu imagem")
            .into_rgba8();
        let mexida = Ajustes {
            darktable_vignette_brightness: 1.0,
            darktable_vignette_scale: 10.0,
            darktable_vignette_falloff_scale: 5.0,
            darktable_vignette_center_x: 0.5,
            darktable_vignette_shape: 3.0,
            ..Default::default()
        };
        assert!(!mexida.vinheta_do_darktable_ligada());
        let saida = motor
            .revelar(&foto, 40, 30, &mexida)
            .expect("o motor não devolveu imagem")
            .into_rgba8();
        assert!(
            saida.as_raw() == neutra.as_raw(),
            "a vinheta desligada mexeu na foto"
        );
    }

    /// 🎞️ **A borda branca do P&B fica creme**: a vinheta do darktable vem antes
    /// da cor da viragem, como o `vignette` antes do `colorbalancergb` — a borda
    /// que ela clareia recebe o tom por cima, e o centro não muda.
    #[test]
    fn a_borda_branca_do_darktable_recebe_a_viragem() {
        let mut motor = motor_pronto();
        let (l, a) = (120u32, 80u32);
        let foto = cinza_retangular(l, a, 110);
        let tom = Ajustes {
            bw_ativo: 1.0,
            processo: 1.0,
            split_highlight_hue: 52.5,
            split_highlight_sat: 100.0,
            split_balance: -57.81,
            split_midtone_hue: 40.0,
            split_midtone_sat: 20.75,
            ..Default::default()
        };
        let com_vinheta = Ajustes {
            darktable_vignette_ativo: 1.0,
            darktable_vignette_brightness: 0.99999,
            darktable_vignette_saturation: 0.147,
            darktable_vignette_scale: 87.82,
            darktable_vignette_falloff_scale: 45.51,
            darktable_vignette_autoratio: 1.0,
            darktable_vignette_shape: 0.48,
            ..tom
        };
        motor.definir_corte(&Corte::inteiro());
        let sem = motor
            .revelar(&foto, l, a, &tom)
            .expect("revelou")
            .into_rgba8();
        let com = motor
            .revelar(&foto, l, a, &com_vinheta)
            .expect("revelou")
            .into_rgba8();
        let meio = (l / 2, a / 2);
        assert_eq!(
            sem.get_pixel(meio.0, meio.1),
            com.get_pixel(meio.0, meio.1),
            "o centro mudou"
        );
        // A meia altura da borda esquerda: clareada, e ainda quente.
        let borda = com.get_pixel(0, a / 2).0;
        let antes = sem.get_pixel(0, a / 2).0;
        assert!(
            borda[1] as i32 > antes[1] as i32 + 30,
            "a vinheta não clareou a borda: {antes:?} → {borda:?}"
        );
        assert!(
            borda[0] as i32 - borda[2] as i32 >= 8,
            "a borda clareada perdeu o creme: {borda:?}"
        );
    }

    /// O caminho da tela e do arquivo: revela a foto inteira com o corte no
    /// motor, e recorta depois.
    fn revelar_e_recortar(
        motor: &mut Motor,
        pixels: &Arc<Vec<u8>>,
        (largura, altura): (u32, u32),
        ajustes: &Ajustes,
        corte: &Corte,
    ) -> image::RgbaImage {
        motor.definir_corte(corte);
        let revelada = motor
            .revelar(pixels, largura, altura, ajustes)
            .expect("o motor não devolveu imagem");
        crate::transformacao::aplicar(&revelada, corte, true).into_rgba8()
    }

    /// O gabarito: recorta **antes** e revela a foto já recortada, sem corte
    /// nenhum no motor. É a ordem do Lightroom e do darktable, onde a vinheta
    /// vem depois do recorte.
    fn recortar_e_revelar(
        motor: &mut Motor,
        pixels: &Arc<Vec<u8>>,
        (largura, altura): (u32, u32),
        ajustes: &Ajustes,
        corte: &Corte,
    ) -> image::RgbaImage {
        let foto = DynamicImage::ImageRgba8(
            image::RgbaImage::from_raw(largura, altura, pixels.to_vec()).expect("os pixels"),
        );
        let recortada = crate::transformacao::aplicar(&foto, corte, true).into_rgba8();
        let (l, a) = recortada.dimensions();
        motor.definir_corte(&Corte::inteiro());
        motor
            .revelar(&Arc::new(recortada.into_raw()), l, a, ajustes)
            .expect("o motor não devolveu imagem")
            .into_rgba8()
    }

    /// A maior diferença entre duas imagens do mesmo tamanho, em níveis, e onde.
    fn pior_diferenca(a: &image::RgbaImage, b: &image::RgbaImage) -> (u8, (u32, u32)) {
        assert_eq!(a.dimensions(), b.dimensions(), "tamanhos diferentes");
        let mut pior = (0u8, (0, 0));
        for (x, y, p) in a.enumerate_pixels() {
            let q = b.get_pixel(x, y);
            for c in 0..3 {
                let d = p.0[c].abs_diff(q.0[c]);
                if d > pior.0 {
                    pior = (d, (x, y));
                }
            }
        }
        pior
    }

    /// Confere a vinheta de um recorte `largura × altura` já recortado: centro
    /// intacto, cantos simétricos e escuros, e — para a pós-corte — a borda
    /// esquerda caindo junto com a de cima.
    ///
    /// ⚠️ **Os cantos são 1 e `largura − 1`**, e não 0 e `largura − 1`: o centro
    /// das duas vinhetas é `largura / 2`, e os pares
    /// simétricos em torno dele são `i` e `largura − i`.
    fn confere_a_vinheta_do_recorte(saida: &image::RgbaImage, rotulo: &str, bordas_juntas: bool) {
        let (w, h) = saida.dimensions();
        let em = |x: u32, y: u32| saida.get_pixel(x, y).0[0] as i32;
        let centro = em(w / 2, h / 2);
        let cantos = [em(1, 1), em(w - 1, 1), em(1, h - 1), em(w - 1, h - 1)];
        let (menor, maior) = (
            *cantos.iter().min().expect("quatro"),
            *cantos.iter().max().expect("quatro"),
        );
        assert!(
            maior - menor <= 1,
            "{rotulo}: os quatro cantos do recorte saíram {cantos:?} — a vinheta não é simétrica nele"
        );
        assert!(
            centro >= 157,
            "{rotulo}: o centro do recorte escureceu para {centro} — era 160"
        );
        assert!(
            maior < centro - 20,
            "{rotulo}: os cantos {cantos:?} mal escureceram perto do centro {centro}"
        );
        if bordas_juntas {
            let (esquerda, cima) = (em(0, h / 2), em(w / 2, 0));
            assert!(
                esquerda.abs_diff(cima) <= 1,
                "{rotulo}: a borda esquerda saiu {esquerda} e a de cima {cima} — \
                 a proporção automática não é a do recorte"
            );
        }
    }

    /// 🚨 **A vinheta é do recorte** — o defeito que o dono viu em 2026-09-13,
    /// no passo-a-passo da nova sessão, com o `RecordarFotos P&B` e o 3:4 da
    /// revelação padrão: *"as vinhetas não estão respeitando o formato do corte"*.
    ///
    /// Numa foto 3:2 com recorte 3:4 no centro, a vinheta medida na foto inteira
    /// deixava as laterais do recorte limpas e escurecia só o topo e a base. A
    /// prova de que agora ela é do recorte é o gabarito: dá o mesmo que recortar
    /// antes e revelar o recorte.
    #[test]
    fn com_corte_3_por_4_na_foto_3_por_2_a_vinheta_e_do_recorte() {
        let mut motor = motor_pronto();
        let tamanho = (120u32, 80u32);
        let foto = cinza_retangular(tamanho.0, tamanho.1, 160);
        // 3:4 no centro: 60 × 80, de x = 30 a 89.
        let corte = Corte::novo(0.25, 0.0, 0.5, 1.0, 0, 0.0, false, false);

        for (rotulo, ajustes, bordas_juntas) in as_tres_vinhetas() {
            let saida = revelar_e_recortar(&mut motor, &foto, tamanho, &ajustes, &corte);
            assert_eq!(saida.dimensions(), (60, 80));
            confere_a_vinheta_do_recorte(&saida, rotulo, bordas_juntas);

            let gabarito = recortar_e_revelar(&mut motor, &foto, tamanho, &ajustes, &corte);
            let (pior, onde) = pior_diferenca(&saida, &gabarito);
            assert!(
                pior <= 1,
                "{rotulo}: em {onde:?} a vinheta difere em {pior} níveis da foto recortada antes"
            );
        }
    }

    /// 🔑 **Com o corte fora do centro, o centro da vinheta vai junto.**
    ///
    /// Medida na foto inteira, a vinheta de um recorte no quadrante de baixo à
    /// direita escurecia o centro do recorte e deixava a borda de dentro clara.
    #[test]
    fn com_corte_deslocado_o_centro_da_vinheta_segue_o_do_recorte() {
        let mut motor = motor_pronto();
        let tamanho = (120u32, 80u32);
        let foto = cinza_retangular(tamanho.0, tamanho.1, 160);
        // 60 × 40, de (60, 20) a (119, 59).
        let corte = Corte::novo(0.5, 0.25, 0.5, 0.5, 0, 0.0, false, false);

        for (rotulo, ajustes, bordas_juntas) in as_tres_vinhetas() {
            let saida = revelar_e_recortar(&mut motor, &foto, tamanho, &ajustes, &corte);
            assert_eq!(saida.dimensions(), (60, 40));
            confere_a_vinheta_do_recorte(&saida, rotulo, bordas_juntas);

            let gabarito = recortar_e_revelar(&mut motor, &foto, tamanho, &ajustes, &corte);
            let (pior, onde) = pior_diferenca(&saida, &gabarito);
            assert!(
                pior <= 1,
                "{rotulo}: em {onde:?} a vinheta difere em {pior} níveis da foto recortada antes"
            );
        }
    }

    /// Com giro de 90°, espelho e endireitamento, a vinheta continua sendo a da
    /// foto recortada antes.
    ///
    /// ⚠️ **Folga de 3 níveis com ângulo**, e só por interpolação: o arquivo
    /// endireitado amostra a revelação entre pixels, e o gabarito revela no
    /// pixel exato. Uma vinheta no lugar errado erra dezenas de níveis.
    #[test]
    fn com_giro_e_endireitamento_a_vinheta_ainda_e_do_recorte() {
        let mut motor = motor_pronto();
        let tamanho = (120u32, 80u32);
        let foto = cinza_retangular(tamanho.0, tamanho.1, 160);
        let casos = [
            (
                "giro 270 com espelho v",
                Corte::novo(0.2, 0.3, 0.4, 0.4, 3, 0.0, false, true),
                1u8,
            ),
            (
                "giro 90, espelho h e 8°",
                Corte::novo(0.25, 0.25, 0.5, 0.5, 1, 8.0, true, false),
                3u8,
            ),
            // 🔑 A perspectiva guiada: o quadro vira projetivo (`linha_w` no
            // WGSL), e a vinheta continua sendo a do recorte já corrigido.
            (
                "perspectiva com giro 90 e 4°",
                Corte::novo(0.25, 0.25, 0.5, 0.5, 1, 4.0, false, false).com_perspectiva(
                    crate::perspectiva::Perspectiva::nova([7.0, -4.0, 1.0], 1.5, 2.0, 0.0),
                ),
                3u8,
            ),
        ];
        for (caso, corte, folga) in casos {
            for (rotulo, ajustes, _) in as_tres_vinhetas() {
                let saida = revelar_e_recortar(&mut motor, &foto, tamanho, &ajustes, &corte);
                let gabarito = recortar_e_revelar(&mut motor, &foto, tamanho, &ajustes, &corte);
                let (pior, onde) = pior_diferenca(&saida, &gabarito);
                assert!(
                    pior <= folga,
                    "{rotulo}, {caso}: em {onde:?} a vinheta difere em {pior} níveis da foto recortada antes"
                );
            }
        }
    }

    /// 🚨 **Sem corte, as vinhetas são as de antes** — e trocar de corte e
    /// voltar não deixa resto no motor.
    ///
    /// A de lente é conferida pela conta de antes: no canto (0, 0) de uma foto
    /// 120×80 a distância normalizada é 1, o fator é `1 − 0,8` e o cinza 160 vira
    /// 32. A pós-corte é conferida contra ela mesma, antes e depois de um corte.
    #[test]
    fn sem_corte_as_vinhetas_sao_as_de_antes() {
        let mut motor = motor_pronto();
        let mut virgem = motor_pronto();
        let (l, a) = (120u32, 80u32);
        let foto = cinza_retangular(l, a, 160);

        for (rotulo, ajustes, _) in as_tres_vinhetas() {
            // Um motor que nunca ouviu falar de corte.
            let nunca = virgem
                .revelar(&foto, l, a, &ajustes)
                .expect("o motor não devolveu imagem")
                .into_rgba8();
            // E um que revelou com corte e voltou para a foto inteira.
            motor.definir_corte(&Corte::novo(0.5, 0.25, 0.5, 0.5, 1, 10.0, true, false));
            let _ = motor.revelar(&foto, l, a, &ajustes);
            motor.definir_corte(&Corte::inteiro());
            let depois = motor
                .revelar(&foto, l, a, &ajustes)
                .expect("o motor não devolveu imagem")
                .into_rgba8();
            assert!(
                nunca.as_raw() == depois.as_raw(),
                "{rotulo}: voltar para a foto inteira não devolveu a revelação sem corte"
            );
            assert!(
                nunca.get_pixel(l / 2, a / 2).0[0] >= 157,
                "{rotulo}: o centro da foto escureceu"
            );
        }

        let lente = virgem
            .revelar(&foto, l, a, &as_tres_vinhetas()[0].1)
            .expect("o motor não devolveu imagem")
            .into_rgba8();
        let canto = lente.get_pixel(0, 0).0[0];
        assert!(
            canto.abs_diff(32) <= 1,
            "vinheta de lente sem corte: o canto saiu {canto}, e a conta de antes dá 32"
        );
    }

    /// ✅ **Os 16 sliders de matiz e luminância do HSL movem a foto.**
    ///
    /// A amostra tem as oito cores do HSL, então cada canal tem onde agir.
    #[test]
    fn o_matiz_e_a_luminancia_do_hsl_movem_a_foto() {
        let mut motor = motor_pronto();
        let entrada = amostra();
        let neutro = revelar_e_colher(&mut motor, entrada.clone(), Ajustes::default());

        // 23–30 é matiz, 31–38 é luminância — um canal por posição.
        for (i, nome) in Ajustes::NOMES.iter().enumerate().take(39).skip(23) {
            let saida = revelar_e_colher(&mut motor, entrada.clone(), com_campo(i, 60.0));
            assert_ne!(
                saida, neutro,
                "`{nome}` (campo {i}) chega ao shader e não moveu um pixel"
            );
        }
    }

    /// 🚨 **A luminância do HSL não pode clarear cinza.**
    ///
    /// Um pixel cinza não tem matiz: `delta == 0` dá `hue == 0`, que cai na
    /// faixa do **vermelho** com peso 1.0. Sem o portão da saturação, arrastar
    /// "HSL / luminância — Vermelho" clarearia **toda** área neutra da foto — e
    /// o slider viraria, calado, um controle global de brilho.
    #[test]
    fn a_luminancia_do_vermelho_nao_mexe_no_cinza() {
        let mut motor = motor_pronto();
        let cinza_puro = cinza(16, 128);

        let neutro = revelar_e_colher(&mut motor, cinza_puro.clone(), Ajustes::default());
        let com_lum = revelar_e_colher(
            &mut motor,
            cinza_puro,
            Ajustes {
                hsl_red_lum: 100.0,
                ..Default::default()
            },
        );

        assert_eq!(
            com_lum, neutro,
            "o cinza não tem matiz — a luminância do vermelho não pode tocá-lo"
        );
    }

    /// 🔑 **O matiz gira a cor; ele não mexe no contraste entre vizinhos.**
    ///
    /// É a mesma medida que acusou o defeito antigo, agora do lado certo: quando
    /// o campo 23 era lido como `nr_luminance`, o contraste local **caía** —
    /// assinatura de borrão. Girando de verdade, ele fica onde estava.
    #[test]
    fn o_matiz_gira_a_cor_sem_borrar() {
        let mut motor = motor_pronto();
        let entrada = amostra();

        let neutro = revelar_e_colher(&mut motor, entrada.clone(), Ajustes::default());
        let girado = revelar_e_colher(
            &mut motor,
            entrada,
            Ajustes {
                hsl_red_hue: 120.0,
                ..Default::default()
            },
        );

        assert_ne!(girado, neutro, "o matiz do vermelho não moveu nada");
        let (antes, depois) = (contraste_local(&neutro), contraste_local(&girado));
        assert!(
            depois > antes / 2,
            "o contraste local caiu de {antes} para {depois} — isso é borrão, não giro de matiz"
        );
    }

    /// 🚨 **A entrada por fragmento revela o mesmo pixel que a por compute.**
    ///
    /// É o teste que autoriza o navegador: o desktop revela por `@compute`, o
    /// site por `@fragment`, e o corpo é um só por construção (`concat!`). O que
    /// este teste prende é o que a construção não prende — que a coordenada do
    /// fragmento (`floor(uv * dims)`) é o mesmo pixel que o `global_id` do
    /// compute, inclusive nas bordas e no último pixel, e que o render pass não
    /// inverte, desloca nem mistura nada.
    ///
    /// Com **todos** os grupos fora do neutro, porque distorção e vinheta são os
    /// únicos que dependem de **onde** o pixel está — e um erro de coordenada só
    /// aparece neles.
    ///
    /// A folga de 1 nível é para a rasterização: a interpolação do `uv` e o
    /// arredondamento do alvo podem diferir do compute no último bit.
    #[test]
    fn o_fragmento_revela_o_mesmo_pixel_que_o_compute() {
        let mut compute = motor_pronto();
        let mut fragmento = Motor::abrir_por(Entrada::Fragmento)
            .expect("nenhum adaptador de GPU para a entrada por fragmento");
        assert_eq!(fragmento.entrada(), Entrada::Fragmento);

        let entrada = amostra();
        let ajustes = Ajustes {
            exposure: 0.4,
            contrast: 1.2,
            temperature: 15.0,
            highlights: -30.0,
            shadows: 25.0,
            clarity: 20.0,
            vibrance: 30.0,
            tone_curve_darks: 15.0,
            hsl_red_hue: 40.0,
            hsl_blue_sat: -30.0,
            hsl_green_lum: 20.0,
            lens_distortion: 35.0,
            lens_vignette_amount: -60.0,
            lens_vignette_midpoint: 20.0,
            nr_luminance: 30.0,
            nr_color: 30.0,
            sharpen_amount: 50.0,
            sharpen_radius: 1.5,
            split_shadow_hue: 35.0,
            split_shadow_sat: 60.0,
            split_highlight_hue: 210.0,
            split_highlight_sat: 40.0,
            split_balance: -20.0,
            grain_amount: 70.0,
            grain_size: 40.0,
            ..Default::default()
        };

        let pelo_compute = revelar_e_colher(&mut compute, entrada.clone(), ajustes);
        let pelo_fragmento = revelar_e_colher(&mut fragmento, entrada.clone(), ajustes);
        let neutro = revelar_e_colher(&mut compute, entrada, Ajustes::default());
        assert_ne!(
            pelo_compute, neutro,
            "os ajustes escolhidos têm de mover a foto"
        );

        let maior_diferenca = pelo_compute
            .iter()
            .zip(&pelo_fragmento)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(0);
        assert!(
            maior_diferenca <= 1,
            "compute e fragmento divergem em até {maior_diferenca} níveis — \
             a coordenada do fragmento não é o pixel do compute"
        );
    }

    /// 🔑 **Sépia é tonalização sobre foto sem cor — e até 2026-09-06 não dava.**
    ///
    /// Temperatura e matiz agem no passo 3 do shader, antes da saturação: numa
    /// foto com `saturation = -1.0` eles pintam uma cor que o passo 9 apaga em
    /// seguida. Este teste é a prova de que o caminho novo existe: o cinza sai
    /// âmbar (`r > g > b`) **e com o mesmo brilho**, que é o que separa uma sépia
    /// de uma foto amarelada.
    #[test]
    fn a_tonalizacao_pinta_de_sepia_uma_foto_sem_cor() {
        let mut motor = motor_pronto();
        let saida = revelar_e_colher(
            &mut motor,
            cinza(16, 128),
            Ajustes {
                saturation: -1.0,
                split_shadow_hue: 35.0,
                split_shadow_sat: 100.0,
                split_highlight_hue: 35.0,
                split_highlight_sat: 100.0,
                ..Default::default()
            },
        );

        let (r, g, b) = (saida[0] as i32, saida[1] as i32, saida[2] as i32);
        assert!(
            r > g && g > b,
            "35° é âmbar: esperava vermelho > verde > azul, saiu ({r}, {g}, {b})"
        );

        let brilho = (0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32).round() as i32;
        assert!(
            (brilho - 128).abs() <= 2,
            "tonalizar não pode mudar o brilho: 128 virou {brilho}"
        );
    }

    /// As duas pontas da escala recebem cores diferentes — e cada pixel a sua.
    ///
    /// A rampa dá um nível de cinza por pixel, então "sombra" e "altas luzes"
    /// aqui são dois pixels concretos: o 20 e o 240.
    #[test]
    fn a_tonalizacao_separa_as_sombras_das_altas_luzes() {
        let mut motor = motor_pronto();
        let saida = revelar_e_colher(
            &mut motor,
            rampa(),
            Ajustes {
                split_shadow_hue: 30.0,
                split_shadow_sat: 100.0,
                split_highlight_hue: 210.0,
                split_highlight_sat: 100.0,
                ..Default::default()
            },
        );

        let quente = |i: usize| saida[i * 4] as i32 - saida[i * 4 + 2] as i32;
        assert!(
            quente(20) > 5,
            "a sombra tinha de puxar para o âmbar, e saiu {}",
            quente(20)
        );
        assert!(
            quente(240) < -5,
            "a alta luz tinha de puxar para o azul, e saiu {}",
            quente(240)
        );
    }

    /// ⚠️ **O balanço move a fronteira, e move para os dois lados.**
    ///
    /// Sem ele a tonalização é uma escolha só; com ele o meio-tom cai para uma
    /// ponta ou para a outra — que é o que decide se a foto lê como "sombra
    /// quente" ou "foto inteira quente".
    #[test]
    fn o_balanco_desloca_a_fronteira_da_tonalizacao() {
        let mut motor = motor_pronto();
        let tonalizada = |motor: &mut Motor, balanco: f32| {
            let saida = revelar_e_colher(
                motor,
                rampa(),
                Ajustes {
                    split_shadow_hue: 30.0,
                    split_shadow_sat: 100.0,
                    split_highlight_hue: 210.0,
                    split_highlight_sat: 100.0,
                    split_balance: balanco,
                    ..Default::default()
                },
            );
            // O meio-tom exato: o pixel 128 da rampa.
            saida[128 * 4] as i32 - saida[128 * 4 + 2] as i32
        };

        let para_a_sombra = tonalizada(&mut motor, -100.0);
        let neutro = tonalizada(&mut motor, 0.0);
        let para_a_luz = tonalizada(&mut motor, 100.0);

        assert!(
            para_a_luz < neutro && neutro < para_a_sombra,
            "o meio-tom tinha de esfriar com o balanço nas altas luzes e esquentar              com ele nas sombras — saiu {para_a_luz}, {neutro}, {para_a_sombra}"
        );
    }

    /// 🚨 **A tonalização não pode manchar o que veio fora da faixa.**
    ///
    /// Contraste, nitidez e as curvas de tom entregam valores abaixo de 0 e
    /// acima de 255 — sempre entregaram, e até 2026-09-06 isso não importava,
    /// porque o `clamp` do fim do shader recolhia tudo. `tonalizar` divide pela
    /// luminância da mistura, e essa divisão inverte de sinal quando a
    /// luminância de entrada é negativa: o pixel explode para dezenas de
    /// milhares e o `clamp` final o deposita num canto puro da roda de cor.
    ///
    /// A rampa é o caso mínimo: os 256 níveis entram lisos, e basta um ajuste
    /// que empurre o escuro abaixo de zero. Os dois aqui vêm de uma varredura
    /// dos 53 controles sobre uma sépia ligada, e são os **extremos do
    /// painel**, não valores de laboratório: contraste 2,0 leva o nível `i` a
    /// `2i - 128`, negativo abaixo do 64; matiz -10 tira 50 do verde. Nos dois
    /// o denominador cruzava o zero em algum nível, e ali dois vizinhos saíam
    /// em cores opostas — salto de 255 num degradê liso.
    #[test]
    fn a_tonalizacao_nao_mancha_o_que_veio_fora_da_faixa() {
        let mut motor = motor_pronto();
        // Uma sépia como a do preset, e o controle que empurra para fora.
        let sepia = Ajustes {
            saturation: -1.0,
            split_shadow_hue: 35.0,
            split_shadow_sat: 60.0,
            split_highlight_hue: 45.0,
            split_highlight_sat: 40.0,
            ..Default::default()
        };
        let casos = [
            (
                "contraste no máximo",
                Ajustes {
                    contrast: 2.0,
                    ..sepia
                },
            ),
            (
                "matiz no mínimo",
                Ajustes {
                    tint: -10.0,
                    ..sepia
                },
            ),
        ];

        for (nome, ajustes) in casos {
            let saida = revelar_e_colher(&mut motor, rampa(), ajustes);

            // A entrada anda de um nível por pixel e todo ajuste aqui é função
            // contínua do nível: nenhum canal tem por que saltar dezenas entre
            // vizinhos.
            for i in 1..256usize {
                for canal in 0..3 {
                    let antes = saida[(i - 1) * 4 + canal] as i32;
                    let agora = saida[i * 4 + canal] as i32;
                    assert!(
                        (agora - antes).abs() <= 24,
                        "{nome}: mancha no pixel {i}, canal {canal} — \
                         {antes} saltou para {agora}"
                    );
                }
            }
        }
    }

    /// O grão muda a foto, é **o mesmo** a cada revelação, e some nas pontas.
    ///
    /// 🚨 **Repetir é requisito, e não detalhe.** O site revela a mesma foto a
    /// cada arrasto de slider e exporta no fim; grão sorteado por revelação daria
    /// uma prévia que nunca é o arquivo, e um "antes/depois" que pisca. Quem
    /// garante é o hash inteiro do shader, que não depende de relógio nem de
    /// quadro.
    #[test]
    fn o_grao_e_sempre_o_mesmo_e_respeita_as_pontas() {
        let mut motor = motor_pronto();
        let com_grao = Ajustes {
            grain_amount: 100.0,
            grain_size: 0.0,
            ..Default::default()
        };

        let meio_tom = cinza(16, 128);
        let primeira = revelar_e_colher(&mut motor, meio_tom.clone(), com_grao);
        let segunda = revelar_e_colher(&mut motor, meio_tom.clone(), com_grao);
        assert_eq!(
            primeira, segunda,
            "o grão tem de ser o mesmo a cada revelação"
        );
        assert_ne!(
            primeira,
            meio_tom.as_slice().to_vec(),
            "o grão tinha de mover o meio-tom"
        );

        // Monocromático: o mesmo delta nos três canais, como prata de filme.
        for pixel in primeira.as_chunks::<4>().0 {
            assert_eq!(
                (pixel[0], pixel[1]),
                (pixel[2], pixel[2]),
                "o grão saiu colorido — é chuvisco de sensor, não prata"
            );
        }

        let preto = cinza(16, 0);
        assert_eq!(
            revelar_e_colher(&mut motor, preto.clone(), com_grao),
            preto.as_slice().to_vec(),
            "no preto fechado não há grão a mostrar — e o clamp o viraria mancha"
        );
    }

    /// O tamanho do grão engrossa o grumo: células maiores, vizinhos iguais.
    ///
    /// A medida é o contraste local — quantos níveis separam pixels vizinhos.
    /// Grão fino muda a cada pixel; grão grosso repete o mesmo valor por vários,
    /// e a soma das diferenças cai.
    #[test]
    fn o_tamanho_do_grao_engrossa_o_grumo() {
        let mut motor = motor_pronto();
        let grao = |motor: &mut Motor, tamanho: f32| {
            contraste_local(&revelar_e_colher(
                motor,
                cinza(16, 128),
                Ajustes {
                    grain_amount: 100.0,
                    grain_size: tamanho,
                    ..Default::default()
                },
            ))
        };

        let fino = grao(&mut motor, 0.0);
        let grosso = grao(&mut motor, 100.0);
        assert!(
            grosso < fino,
            "grão de cinco pixels tinha de ter menos contraste entre vizinhos              que o de um pixel — saiu {grosso} contra {fino}"
        );
    }

    /// Soltar os recursos não muda a foto: a próxima revelação recria o que
    /// precisa e sai igual, byte a byte.
    #[test]
    fn soltar_os_recursos_esvazia_o_cache_e_a_foto_sai_igual() {
        let mut motor = motor_pronto();
        let ajustes = Ajustes {
            exposure: 0.5,
            contrast: 1.2,
            ..Default::default()
        };
        let antes = revelar_e_colher(&mut motor, cinza(16, 90), ajustes);
        assert!(!motor.cache.is_empty());
        motor.soltar_recursos();
        assert!(motor.cache.is_empty());
        assert_eq!(revelar_e_colher(&mut motor, cinza(16, 90), ajustes), antes);
    }

    /// O motor de compute não desenha em alvo alheio, e diz isso com `None`.
    #[test]
    fn o_compute_nao_desenha_em_alvo_de_quem_chama() {
        let mut motor = motor_pronto();
        let textura = motor.dispositivo.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 16,
                height: 16,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMATO_DE_LEITURA,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let vista = textura.create_view(&Default::default());
        assert_eq!(
            motor.desenhar(
                &cinza(16, 1),
                16,
                16,
                &Ajustes::default(),
                &vista,
                FORMATO_DE_LEITURA
            ),
            None
        );
    }
}
