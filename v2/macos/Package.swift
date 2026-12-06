// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "AgentsDockV2Mac",
    platforms: [
        .macOS(.v14)
    ],
    products: [
        .library(name: "AgentsDockCoreSwift", targets: ["AgentsDockCoreSwift"]),
        .executable(name: "AgentsDockV2", targets: ["AgentsDockMacApp"]),
        .executable(name: "AgentsDockWebView", targets: ["AgentsDockWebViewApp"]),
    ],
    targets: [
        .systemLibrary(
            name: "CAgentsDockCore",
            path: "Sources/CAgentsDockCore"
        ),
        .systemLibrary(
            name: "CAgentsDockDesktopHost",
            path: "Sources/CAgentsDockDesktopHost"
        ),
        .target(
            name: "AgentsDockCoreSwift",
            dependencies: ["CAgentsDockCore"],
            path: "Sources/AgentsDockCoreSwift",
            linkerSettings: [
                .unsafeFlags(["-L../target/debug", "-L../target/release", "-lagentsdock_core"], .when(configuration: .debug)),
                .unsafeFlags(["-L../target/release", "-L../target/debug", "-lagentsdock_core"], .when(configuration: .release)),
                .linkedLibrary("z"),
                .linkedLibrary("iconv"),
                .linkedFramework("Security"),
                .linkedFramework("SystemConfiguration"),
                .linkedFramework("CoreFoundation"),
            ]
        ),
        .executableTarget(
            name: "AgentsDockMacApp",
            dependencies: ["AgentsDockCoreSwift"],
            path: "Sources/AgentsDockMacApp",
            resources: [
                .copy("Resources")
            ]
        ),
        .executableTarget(
            name: "AgentsDockWebViewApp",
            dependencies: ["CAgentsDockDesktopHost"],
            path: "Sources/AgentsDockWebViewApp",
            linkerSettings: [
                .unsafeFlags(["-L../target/release-client", "-L../target/release", "-L../target/debug", "-lagentsdock_desktop_host"]),
                .linkedLibrary("z"),
                .linkedLibrary("iconv"),
                .linkedFramework("WebKit"),
                .linkedFramework("AppKit"),
                .linkedFramework("Carbon"),
                .linkedFramework("UserNotifications"),
                .linkedFramework("Security"),
                .linkedFramework("SystemConfiguration"),
                .linkedFramework("CoreFoundation"),
            ]
        ),
        .testTarget(
            name: "AgentsDockMacTests",
            dependencies: ["AgentsDockCoreSwift"],
            path: "Tests/AgentsDockMacTests"
        ),
    ]
)
