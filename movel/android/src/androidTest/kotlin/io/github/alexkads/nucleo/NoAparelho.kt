package io.github.alexkads.nucleo

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.ext.junit.runners.AndroidJUnit4
import java.nio.ByteBuffer
import kotlin.math.abs
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith

/** O motor num Android de verdade, pelo mesmo caminho que o app usa. */
@RunWith(AndroidJUnit4::class)
class NoAparelho {
    private fun arquivo(nome: String) =
        InstrumentationRegistry.getInstrumentation().context.assets.open(nome).use { it.readBytes() }

    private val foto = arquivo("foto.jpg")
    private val parametros = Parametros(
        ajustes = String(arquivo("ajustes.json")),
        enquadramento = Enquadramento(x = 0.1f, largura = 0.8f, angulo = 1.5f),
    )

    /**
     * O critério da ponte: a foto do celular é a do desktop. A folga é da outra GPU e de o Android
     * abrir o JPEG com outro decodificador: meio nível em média, e nenhum pixel além de 8 em 255.
     */
    @Test fun aFotoSaiIgualADoDesktop() = Revelador.abrir().use { motor ->
        val jpeg = motor.arquivo(foto, parametros, 95u, null)
        val nossa = BitmapFactory.decodeByteArray(jpeg, 0, jpeg.size)
        val referencia = arquivo("referencia.png").let { BitmapFactory.decodeByteArray(it, 0, it.size) }
        assertEquals(referencia.width to referencia.height, nossa.width to nossa.height)
        var pior = 0
        var soma = 0L
        for (y in 0 until nossa.height) for (x in 0 until nossa.width) {
            val a = nossa.getPixel(x, y); val b = referencia.getPixel(x, y)
            for (d in intArrayOf(0, 8, 16)) {
                val diferenca = abs(((a shr d) and 255) - ((b shr d) and 255))
                pior = maxOf(pior, diferenca)
                soma += diferenca
            }
        }
        val media = soma.toDouble() / (3L * nossa.width * nossa.height)
        println("diferença do desktop: média $media, pior $pior")
        assertTrue("média $media, pior $pior", media <= 0.5 && pior <= 8)
    }

    /** Os bytes da prévia entram no Bitmap como vêm. */
    @Test fun aPreviaEntraNoBitmap() = Revelador.abrir().use { motor ->
        val tamanho = motor.carregar(foto, 400u)
        val quadro = motor.previa(Parametros("", Enquadramento()), true, Nitidez.INTEIRA)
        assertEquals(tamanho.largura to tamanho.altura, quadro.largura to quadro.altura)
        val bitmap = Bitmap.createBitmap(quadro.largura.toInt(), quadro.altura.toInt(), Bitmap.Config.ARGB_8888)
        bitmap.copyPixelsFromBuffer(ByteBuffer.wrap(quadro.rgba))
        val i = (quadro.rgba.size / 2 / 4) * 4
        val meio = bitmap.getPixel((i / 4) % bitmap.width, (i / 4) / bitmap.width)
        assertEquals(quadro.rgba[i].toInt() and 255, (meio shr 16) and 255)
        assertEquals(quadro.rgba[i + 2].toInt() and 255, meio and 255)
    }

    @Test fun oErroChegaComoExcecaoDoKotlin(): Unit = Revelador.abrir().use { motor ->
        assertThrows(ErroDaRevelacao.SemFoto::class.java) {
            motor.previa(parametros, true, Nitidez.RASCUNHO)
        }
        assertThrows(ErroDaRevelacao.Arquivo::class.java) { motor.carregar(ByteArray(10), 400u) }
        assertThrows(ErroDaRevelacao.Parametros::class.java) {
            motor.arquivo(foto, parametros.copy(ajustes = "{"), 90u, null)
        }
    }
}
