plugins { id("com.android.library") version "9.5.3" }

android {
    namespace = "io.github.alexkads.nucleo"
    compileSdk = 37
    defaultConfig {
        minSdk = 26
        consumerProguardFiles("regras-do-app.pro")
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
    }
    sourceSets.named("main") {
        kotlin.directories += "build/gerado/kotlin"
        jniLibs.directories += "build/gerado/jni"
    }
    compileOptions { sourceCompatibility = JavaVersion.VERSION_17; targetCompatibility = JavaVersion.VERSION_17 }
}

dependencies {
    // A ponte entre o Kotlin e o C que o UniFFI usa. Quem consome o AAR pelo
    // arquivo declara a mesma linha: o arquivo sozinho não leva dependências.
    api("net.java.dev.jna:jna:5.19.1@aar")
    // Só as anotações do código gerado; nada disso vai para o app.
    compileOnly("androidx.annotation:annotation:1.9.1")
    androidTestImplementation("androidx.test:runner:1.7.0")
    androidTestImplementation("androidx.test.ext:junit:1.3.0")
}
