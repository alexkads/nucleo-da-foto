// O pacote Android do núcleo: só o Kotlin gerado e as bibliotecas do Rust.
// Quem chama é o scripts/construir-movel.sh, que põe os dois em build/gerado.
pluginManagement { repositories { google(); mavenCentral(); gradlePluginPortal() } }
dependencyResolutionManagement {
    repositoriesMode = RepositoriesMode.FAIL_ON_PROJECT_REPOS
    repositories { google(); mavenCentral() }
}
rootProject.name = "nucleo-movel"
