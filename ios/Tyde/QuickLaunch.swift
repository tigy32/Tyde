import AppIntents
import Foundation
import UIKit

/// The single host controller for this process. A Shortcut may start Tyde
/// before any scene exists; the scene later adopts that host.
@MainActor
enum TydeHostRegistry {
    private static var current: TydeHostController?

    /// The host for a connecting scene, and whether the caller must start it.
    static func forScene() -> (host: TydeHostController, needsStart: Bool) {
        if let current { return (current, false) }
        let host = TydeHostController()
        current = host
        return (host, true)
    }

    static func running() -> TydeHostController {
        if let current { return current }
        let host = TydeHostController()
        current = host
        host.start()
        return host
    }
}

enum QuickLaunchCatalogStore {
    private struct Host: Codable {
        let label: String
        let projects: [NativeQuickLaunchProject]
    }

    private static let key = "tyde.quickLaunch.catalog.v1"

    /// Hosts the client no longer lists were unpaired; a listed host whose
    /// projects are still unknown this session keeps its last known projects.
    static func merge(_ catalog: NativeQuickLaunchCatalog) throws {
        let stored = try load()
        var next: [String: Host] = [:]
        for host in catalog.hosts {
            next[host.host_id] = Host(label: host.label,
                                      projects: host.projects ?? stored[host.host_id]?.projects ?? [])
        }
        UserDefaults.standard.set(try JSONEncoder().encode(next), forKey: key)
    }

    static func projects() throws -> [TydeProjectEntity] {
        let hosts = try load()
        return hosts.sorted { $0.value.label < $1.value.label }.flatMap { hostId, host in
            host.projects.map {
                TydeProjectEntity(hostId: hostId, projectId: $0.id, name: $0.name,
                                  hostLabel: hosts.count > 1 ? host.label : nil)
            }
        }
    }

    private static func load() throws -> [String: Host] {
        guard let data = UserDefaults.standard.data(forKey: key) else { return [:] }
        return try JSONDecoder().decode([String: Host].self, from: data)
    }
}

struct TydeProjectEntity: AppEntity {
    static let typeDisplayRepresentation: TypeDisplayRepresentation = "Tyde Project"
    static let defaultQuery = TydeProjectQuery()

    let id: String
    let hostId: String
    let projectId: String
    let name: String
    let hostLabel: String?

    init(hostId: String, projectId: String, name: String, hostLabel: String?) {
        id = hostId + "\u{1F}" + projectId
        self.hostId = hostId
        self.projectId = projectId
        self.name = name
        self.hostLabel = hostLabel
    }

    var displayRepresentation: DisplayRepresentation {
        guard let hostLabel else { return DisplayRepresentation(title: "\(name)") }
        return DisplayRepresentation(title: "\(name)", subtitle: "\(hostLabel)")
    }
}

struct TydeProjectQuery: EntityStringQuery {
    func entities(for identifiers: [String]) async throws -> [TydeProjectEntity] {
        try QuickLaunchCatalogStore.projects().filter { identifiers.contains($0.id) }
    }

    func entities(matching string: String) async throws -> [TydeProjectEntity] {
        try QuickLaunchCatalogStore.projects().filter { $0.name.localizedCaseInsensitiveContains(string) }
    }

    func suggestedEntities() async throws -> [TydeProjectEntity] {
        try QuickLaunchCatalogStore.projects()
    }
}

struct StartTydeAgentIntent: AppIntent {
    static let title: LocalizedStringResource = "Start Tyde Agent"
    static let description = IntentDescription("Starts a new agent in a Tyde project with your request and an optional screenshot.")
    // iOS stops a backgrounded web view's WebRTC traffic within seconds, so
    // the agent can only be started while Tyde is in the foreground.
    static let openAppWhenRun = true

    @Parameter(title: "Project")
    var project: TydeProjectEntity

    @Parameter(title: "Request", requestValueDialog: "What's wrong?")
    var prompt: String

    @Parameter(title: "Screenshot", supportedContentTypes: [.image])
    var screenshot: IntentFile?

    static var parameterSummary: some ParameterSummary {
        Summary("Start a Tyde agent in \(\.$project)") {
            \.$prompt
            \.$screenshot
        }
    }

    @MainActor
    func perform() async throws -> some IntentResult & ProvidesDialog {
        let image = try screenshot.map { try QuickLaunchImage.jpegBase64($0.data) }
        let request = NativeQuickLaunchRequest(host_id: project.hostId, project_id: project.projectId,
                                               prompt: prompt, image_jpeg_base64: image)
        _ = try await TydeHostRegistry.running().quickLaunch(request)
        return .result(dialog: "Started a Tyde agent in \(project.name).")
    }
}

enum QuickLaunchImage {
    private static let maximumSide: CGFloat = 2048

    static func jpegBase64(_ data: Data) throws -> String {
        guard let image = UIImage(data: data) else { throw HostError("The screenshot could not be read") }
        let pixels = CGSize(width: image.size.width * image.scale, height: image.size.height * image.scale)
        let ratio = min(1, maximumSide / max(pixels.width, pixels.height))
        let size = CGSize(width: (pixels.width * ratio).rounded(), height: (pixels.height * ratio).rounded())
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        format.opaque = true
        let rendered = UIGraphicsImageRenderer(size: size, format: format).image { _ in
            image.draw(in: CGRect(origin: .zero, size: size))
        }
        guard let jpeg = rendered.jpegData(compressionQuality: 0.85) else {
            throw HostError("The screenshot could not be encoded")
        }
        return jpeg.base64EncodedString()
    }
}
