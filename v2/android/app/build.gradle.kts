import org.gradle.api.GradleException

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
}

val releaseStoreFilePath = (project.findProperty("AGENTSDOCK_RELEASE_STORE_FILE") as String?)
    ?: System.getenv("AGENTSDOCK_RELEASE_STORE_FILE")
    ?: System.getenv("AGENTSDOCK_ANDROID_KEYSTORE_PATH")
val releaseStorePassword = (project.findProperty("AGENTSDOCK_RELEASE_STORE_PASSWORD") as String?)
    ?: System.getenv("AGENTSDOCK_RELEASE_STORE_PASSWORD")
    ?: System.getenv("AGENTSDOCK_ANDROID_KEYSTORE_PASSWORD")
val releaseKeyAlias = (project.findProperty("AGENTSDOCK_RELEASE_KEY_ALIAS") as String?)
    ?: System.getenv("AGENTSDOCK_RELEASE_KEY_ALIAS")
    ?: System.getenv("AGENTSDOCK_ANDROID_KEY_ALIAS")
val releaseKeyPassword = (project.findProperty("AGENTSDOCK_RELEASE_KEY_PASSWORD") as String?)
    ?: System.getenv("AGENTSDOCK_RELEASE_KEY_PASSWORD")
    ?: System.getenv("AGENTSDOCK_ANDROID_KEY_PASSWORD")

val hasReleaseSigning = !releaseStoreFilePath.isNullOrBlank() &&
    !releaseStorePassword.isNullOrBlank() &&
    !releaseKeyAlias.isNullOrBlank() &&
    !releaseKeyPassword.isNullOrBlank()

android {
    namespace = "com.agentsdock.v2"
    compileSdk = 36

    defaultConfig {
        applicationId = "com.zhengyiluo.agentsdock.v2"
        minSdk = 26
        targetSdk = 35
        versionCode = 200
        versionName = "2.0.0-rust-native"

        ndk {
            abiFilters += listOf("arm64-v8a")
        }
    }

    packaging {
        jniLibs {
            // Preserve 16 KB page-aligned uncompressed ELF .so for Android 15+.
            useLegacyPackaging = false
        }
    }

    signingConfigs {
        if (hasReleaseSigning) {
            create("release") {
                storeFile = file(releaseStoreFilePath!!)
                storePassword = releaseStorePassword
                keyAlias = releaseKeyAlias
                keyPassword = releaseKeyPassword
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
            // Fail closed: never sign release artifacts with the debug keystore.
            if (hasReleaseSigning) {
                signingConfig = signingConfigs.getByName("release")
            }
        }
        create("sideload") {
            initWith(getByName("release"))
            matchingFallbacks += listOf("release")
            signingConfig = if (hasReleaseSigning) {
                signingConfigs.getByName("release")
            } else {
                signingConfigs.getByName("debug")
            }
        }
        debug {
            isMinifyEnabled = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions {
        jvmTarget = "17"
    }
    buildFeatures {
        compose = true
    }
    testOptions {
        unitTests.isReturnDefaultValues = true
    }
}

gradle.taskGraph.whenReady {
    val requestsReleaseArtifact = allTasks.any { task ->
        task.project.path == project.path &&
            (task.name.contains("Release") &&
                (task.name.startsWith("assemble") ||
                    task.name.startsWith("bundle") ||
                    task.name.startsWith("package")))
    }
    if (requestsReleaseArtifact && !hasReleaseSigning) {
        throw GradleException(
            "Release builds require explicit release signing credentials " +
                "(AGENTSDOCK_RELEASE_STORE_FILE, AGENTSDOCK_RELEASE_STORE_PASSWORD, " +
                "AGENTSDOCK_RELEASE_KEY_ALIAS, AGENTSDOCK_RELEASE_KEY_PASSWORD); refusing unsigned or debug-signed release."
        )
    }
}

dependencies {
    val composeBom = platform("androidx.compose:compose-bom:2025.02.00")
    implementation(composeBom)
    implementation("androidx.core:core-ktx:1.15.0")
    implementation("androidx.activity:activity-compose:1.10.1")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-graphics")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.foundation:foundation")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.9.0")

    testImplementation("junit:junit:4.13.2")
    testImplementation("org.json:json:20240303")
}
