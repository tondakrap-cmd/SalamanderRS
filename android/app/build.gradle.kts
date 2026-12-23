plugins {
    id("com.android.application") version "8.13.2"
    id("org.jetbrains.kotlin.android") version "2.2.20"
}

// The version is kept in one place, Cargo.toml.
val version = providers.fileContents(rootProject.layout.projectDirectory.file("../Cargo.toml")).asText.get()
    .lineSequence().first { it.startsWith("version = ") }.substringAfter('"').substringBefore('"')
val keystore: String? = System.getenv("SALAMANDER_KEYSTORE")

android {
    namespace = "cz.k4.salamander"
    compileSdk = 36

    defaultConfig {
        applicationId = "cz.k4.salamander"
        minSdk = 26
        targetSdk = 35
        versionName = version
        versionCode = version.split('.').fold(0) { code, part -> code * 1000 + part.toInt() }
    }

    signingConfigs {
        if (keystore != null) {
            create("release") {
                storeFile = file(keystore)
                storePassword = System.getenv("SALAMANDER_KEYSTORE_PASSWORD")
                keyAlias = System.getenv("SALAMANDER_KEY_ALIAS")
                keyPassword = System.getenv("SALAMANDER_KEY_PASSWORD") ?: System.getenv("SALAMANDER_KEYSTORE_PASSWORD")
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            // Without a key of your own the package is signed with the local debug key.
            signingConfig = signingConfigs.getByName(if (keystore != null) "release" else "debug")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    lint {
        // The application is Czech only and lives outside Google Play.
        disable += setOf("SetTextI18n", "HardcodedText", "OldTargetApi", "ScopedStorage")
    }
}

dependencies {
    testImplementation("junit:junit:4.13.2")
}

kotlin {
    compilerOptions {
        jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17)
    }
}
