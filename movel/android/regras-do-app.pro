# O JNA acha as classes e os campos pelo nome, em tempo de execução.
-keep class com.sun.jna.** { *; }
-keep class * implements com.sun.jna.** { *; }
-keep class io.github.alexkads.nucleo.** { *; }
-dontwarn java.awt.**
