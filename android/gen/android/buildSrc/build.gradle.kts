plugins {
    `kotlin-dsl`
}

gradlePlugin {
    plugins {
        create("pluginsForCoolKids") {
            id = "rust"
            implementationClass = "RustPlugin"
        }
    }
}

repositories {
    google()
    mavenCentral()
}

dependencies {
    compileOnly(gradleApi())
    implementation("com.android.tools.build:gradle:9.5.2")
    // AGP brings its Kotlin Gradle plugin into the parent class loader.
    runtimeOnly("org.jetbrains.kotlin:kotlin-gradle-plugin:2.4.21")
    implementation("org.apache.commons:commons-compress:1.27.1")
}

