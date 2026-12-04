# nucleo-movel

O motor de revelação para apps nativos de celular: Kotlin e Swift gerados por
[UniFFI](https://mozilla.github.io/uniffi-rs/), sobre o `revelacao-core` e o `foto-codec`.

As telas, a rede e o que cada produto grava ficam no app. Aqui entram os bytes do arquivo e os
parâmetros, e saem a prévia em RGBA e o JPEG final, o mesmo do desktop.

## Kotlin

```kotlin
// Fora da linha da tela, sempre.
val motor = withContext(Dispatchers.Default) { Revelador.abrir() } // ErroDaRevelacao.SemGpu: sem edição
motor.carregar(copiaDeTrabalho, 1080u)

val p = Parametros(ajustes = """{"exposure":0.4,"processo":1}""", enquadramento = Enquadramento())
val quadro = motor.previa(p, recortar = true, nitidez = Nitidez.RASCUNHO) // dedo arrastando
bitmap.copyPixelsFromBuffer(ByteBuffer.wrap(quadro.rgba))                 // ARGB_8888

val jpeg = motor.arquivo(original, p, 92u, null) // ao salvar
motor.close()
```

## Swift

```swift
let motor = try Revelador.abrir()
_ = try motor.carregar(arquivo: copiaDeTrabalho, ladoMaximo: 1440)
let p = Parametros(ajustes: #"{"exposure":0.4,"processo":1}"#, enquadramento: Enquadramento())
let quadro = try motor.previa(parametros: p, recortar: true, nitidez: .rascunho)
let jpeg = try motor.arquivo(original: original, parametros: p, qualidade: 92, ladoMaximo: nil)
```

## Os pacotes

`scripts/construir-movel.sh android` monta o AAR (`arm64-v8a` e `x86_64`, páginas de 16 KB), e
`scripts/construir-movel.sh apple` monta o XCFramework. Os testes no aparelho ficam em `movel/`:

```sh
movel/android/gradlew -p movel/android connectedDebugAndroidTest
```

Quem usa o AAR pelo arquivo declara também `net.java.dev.jna:jna:5.19.1@aar`.

## Quanto custa num celular simples

Samsung A20 (Exynos 7884, Mali-G71, 3 GB, Android 11), foto de 24 MP, em 04/dez/2026, com
`examples/prova.rs`:

| O quê | Tempo |
|---|---:|
| Abrir o motor | 1,8 s |
| Prévia 1080 px, rascunho (o dedo arrastando) | 65 ms |
| Prévia 1080 px, inteira (o dedo soltou) | 150 ms |
| Arquivo em 24 MP | 7,3 s, com pico de 800 MB |
| Arquivo com 3000 px de lado | 5,1 s, com pico de 475 MB |

O JPEG de 24 MP difere do feito num Mac em no máximo 4 níveis de 255 num pixel, e em 0,0003 na média.

Parte do [nucleo-da-foto](../../README.md). Licença MIT.
