import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    kotlin("jvm") version "2.4.21"
    `java-library`
    `maven-publish`
}

group = "ai.docling.rs"

// The workspace version is the only one (release.sh bumps it), as for every other binding.
version = file("../../Cargo.toml").readLines()
    .first { it.startsWith("version = ") }
    .substringAfter('"').substringBefore('"')

repositories { mavenCentral() }

dependencies {
    // Flow and JsonObject are part of the public API, JNA is not.
    api("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
    api("org.jetbrains.kotlinx:kotlinx-serialization-json:1.13.0")
    implementation("net.java.dev.jna:jna:5.19.1")

    testImplementation(kotlin("test"))
    testImplementation("org.jetbrains.kotlinx:kotlinx-coroutines-test:1.11.0")
}

kotlin {
    explicitApi()
    compilerOptions {
        jvmTarget = JvmTarget.JVM_17
        freeCompilerArgs.add("-Xjdk-release=17")
        allWarningsAsErrors = true
    }
}

java {
    sourceCompatibility = JavaVersion.VERSION_17
    targetCompatibility = JavaVersion.VERSION_17
    withSourcesJar()
}

publishing {
    publications {
        create<MavenPublication>("maven") { from(components["java"]) }
    }
}

tasks.test {
    useJUnitPlatform()
    // Faster, and it converts from many threads at once, which callers will too.
    systemProperty("junit.jupiter.execution.parallel.enabled", true)
    systemProperty("junit.jupiter.execution.parallel.mode.default", "concurrent")
    // The native tests read these; a new library must rerun them.
    val library = providers.environmentVariable("DOCLING_FFI_LIB")
    inputs.property("nativeLibrary", library.orElse(""))
    library.orNull?.let { inputs.file(it).withPropertyName("nativeLibraryFile") }
    inputs.property("models", providers.environmentVariable("DOCLING_RS_MODELS_DIR").orElse(""))
    inputs.property("requireNative", providers.environmentVariable("DOCLING_KT_REQUIRE_NATIVE").orElse(""))
    // The fixtures and expected outputs live in the Rust crates.
    inputs.dir("../docling/tests/data").withPropertyName("expected")
    inputs.dir("../../tests/data").withPropertyName("corpus")
    testLogging {
        events("skipped", "failed")
        exceptionFormat = org.gradle.api.tasks.testing.logging.TestExceptionFormat.FULL
    }
}
