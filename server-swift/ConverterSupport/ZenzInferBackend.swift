import Foundation
#if os(Windows)
import WinSDK
#endif

public struct ZenzBackendDiagnostics: Sendable, Equatable {
    public let engine: String
    public let dllPath: String?
    public let threads: Int
    public let contextSize: Int

    public init(engine: String, dllPath: String?, threads: Int, contextSize: Int) {
        self.engine = engine
        self.dllPath = dllPath
        self.threads = threads
        self.contextSize = contextSize
    }
}

private final class ZenzBackendDiagnosticsStore: @unchecked Sendable {
    private let lock = NSLock()
    private var current = ZenzBackendDiagnostics(
        engine: "none",
        dllPath: nil,
        threads: 0,
        contextSize: 0
    )

    func update(_ value: ZenzBackendDiagnostics) {
        lock.lock()
        defer { lock.unlock() }
        current = value
    }

    func get() -> ZenzBackendDiagnostics {
        lock.lock()
        defer { lock.unlock() }
        return current
    }
}

extension KanaKanjiConverterEngineRuntime {
    nonisolated(unsafe) private static let zenzDiagnosticsStore = ZenzBackendDiagnosticsStore()

    /// Most recent process-wide Zenz backend initialization outcome (updated on both success and failure).
    public static var activeZenzBackendDiagnostics: ZenzBackendDiagnostics {
        zenzDiagnosticsStore.get()
    }

    package static func recordActiveZenzBackend(
        engine: String,
        dllPath: String?,
        threads: Int,
        contextSize: Int
    ) {
        zenzDiagnosticsStore.update(
            ZenzBackendDiagnostics(
                engine: engine,
                dllPath: dllPath,
                threads: threads,
                contextSize: contextSize
            )
        )
    }

    package static func recordZenzBackendFailure() {
        zenzDiagnosticsStore.update(
            ZenzBackendDiagnostics(
                engine: "failed",
                dllPath: nil,
                threads: 0,
                contextSize: 0
            )
        )
    }
}

enum ZenzEnginePreference: Equatable {
    case auto
    case forceZenzInfer
    case forceLlama

    static func current() -> ZenzEnginePreference {
        let raw = ProcessInfo.processInfo.environment["AZOOKEY_ZENZ_ENGINE"]?
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased() ?? ""
        switch raw {
        case "zenzinfer":
            return .forceZenzInfer
        case "llama":
            return .forceLlama
        default:
            return .auto
        }
    }
}

#if os(Windows)
private typealias ZenzOpenFn = @convention(c) (
    UnsafePointer<CChar>?,
    Int,
    Int,
    UnsafeMutablePointer<OpaquePointer?>?
) -> UnsafePointer<CChar>?
private typealias ZenzCloseFn = @convention(c) (OpaquePointer?) -> Void
private typealias ZenzResetFn = @convention(c) (OpaquePointer?) -> Void
private typealias ZenzVocabSizeFn = @convention(c) (OpaquePointer?) -> Int
private typealias ZenzContextSizeFn = @convention(c) (OpaquePointer?) -> Int
private typealias ZenzEosTokenFn = @convention(c) (OpaquePointer?) -> UInt16
private typealias ZenzTokenizeFn = @convention(c) (
    OpaquePointer?,
    UnsafePointer<CChar>?,
    UnsafeMutablePointer<UInt16>?,
    Int,
    UnsafeMutablePointer<Int>?
) -> UnsafePointer<CChar>?
private typealias ZenzPieceFn = @convention(c) (
    OpaquePointer?,
    UInt16,
    UnsafeMutablePointer<UnsafePointer<UInt8>?>?,
    UnsafeMutablePointer<Int>?
) -> UnsafePointer<CChar>?
private typealias ZenzEvaluateRangeFn = @convention(c) (
    OpaquePointer?,
    UnsafePointer<UInt16>?,
    Int,
    Int,
    UnsafeMutablePointer<UnsafePointer<Float>?>?,
    UnsafeMutablePointer<Int>?,
    UnsafeMutablePointer<Int>?
) -> UnsafePointer<CChar>?

private struct ZenzInferCAPI {
    // Retained for process lifetime so resolved function pointers stay valid.
    let module: HMODULE
    let dllPath: String
    let open: ZenzOpenFn
    let close: ZenzCloseFn
    let reset: ZenzResetFn
    let vocabSize: ZenzVocabSizeFn
    let contextSize: ZenzContextSizeFn
    let eosToken: ZenzEosTokenFn
    let tokenize: ZenzTokenizeFn
    let piece: ZenzPieceFn
    let evaluateRange: ZenzEvaluateRangeFn
}

private enum ZenzInferLoadResult {
    case loaded(ZenzInferCAPI)
    case unavailable(String)
}

private final class ZenzInferLibraryCache: @unchecked Sendable {
    private let lock = NSLock()
    private var cached: ZenzInferLoadResult?

    func resolve() -> ZenzInferLoadResult {
        lock.lock()
        defer { lock.unlock() }
        if let cached {
            return cached
        }
        let result = Self.loadFromLlamaSiblingDirectory()
        cached = result
        return result
    }

    private static func wideString(_ string: String) -> [UInt16] {
        Array(string.utf16) + [0]
    }

    private static func moduleFilePath(_ module: HMODULE) -> String? {
        var capacity = 1024
        while capacity <= 32768 {
            var buffer = [UInt16](repeating: 0, count: capacity)
            SetLastError(0)
            let length = Int(GetModuleFileNameW(module, &buffer, DWORD(capacity)))
            let lastError = GetLastError()
            if length == 0 {
                return nil
            }
            if length < capacity && lastError != DWORD(ERROR_INSUFFICIENT_BUFFER) {
                return String(decoding: buffer[..<length], as: UTF16.self)
            }
            capacity *= 2
        }
        return nil
    }

    private static func loadProc<T>(_ module: HMODULE, _ name: String, as type: T.Type) -> T? {
        guard let symbol = GetProcAddress(module, name) else {
            return nil
        }
        return unsafeBitCast(symbol, to: T.self)
    }

    private static func loadFromLlamaSiblingDirectory() -> ZenzInferLoadResult {
        let llamaName = wideString("llama.dll")
        guard let llamaModule = llamaName.withUnsafeBufferPointer({ GetModuleHandleW($0.baseAddress) }) else {
            return .unavailable("llama.dll is not loaded in this process")
        }
        guard let llamaPath = moduleFilePath(llamaModule) else {
            return .unavailable("failed to resolve loaded llama.dll path")
        }

        let runtimeDirURL = URL(fileURLWithPath: llamaPath).deletingLastPathComponent()
        let dirName = runtimeDirURL.lastPathComponent.lowercased()
        if dirName == "llama_cuda" || dirName == "llama_vulkan" {
            return .unavailable("GPU llama runtime directory (\(dirName)) is active")
        }

        let dllURL = runtimeDirURL.appendingPathComponent("libzenzinfer.dll")
        let dllPath = dllURL.path
        var isDirectory: ObjCBool = false
        guard FileManager.default.fileExists(atPath: dllPath, isDirectory: &isDirectory),
              !isDirectory.boolValue
        else {
            return .unavailable("libzenzinfer.dll not found next to llama.dll at \(dllPath)")
        }

        let widePath = wideString(dllPath)
        let flags = DWORD(LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)
        guard let module = widePath.withUnsafeBufferPointer({ LoadLibraryExW($0.baseAddress, nil, flags) }) else {
            return .unavailable("LoadLibraryExW failed for \(dllPath) (error=\(GetLastError()))")
        }

        guard let open = loadProc(module, "zenz_open", as: ZenzOpenFn.self),
              let close = loadProc(module, "zenz_close", as: ZenzCloseFn.self),
              let reset = loadProc(module, "zenz_reset", as: ZenzResetFn.self),
              let vocabSize = loadProc(module, "zenz_vocab_size", as: ZenzVocabSizeFn.self),
              let contextSize = loadProc(module, "zenz_context_size", as: ZenzContextSizeFn.self),
              let eosToken = loadProc(module, "zenz_eos_token", as: ZenzEosTokenFn.self),
              let tokenize = loadProc(module, "zenz_tokenize", as: ZenzTokenizeFn.self),
              let piece = loadProc(module, "zenz_piece", as: ZenzPieceFn.self),
              let evaluateRange = loadProc(module, "zenz_evaluate_range", as: ZenzEvaluateRangeFn.self)
        else {
            _ = FreeLibrary(module)
            return .unavailable("libzenzinfer.dll at \(dllPath) is missing required ZenzInfer range-evaluation ABI symbols")
        }

        return .loaded(
            ZenzInferCAPI(
                module: module,
                dllPath: dllPath,
                open: open,
                close: close,
                reset: reset,
                vocabSize: vocabSize,
                contextSize: contextSize,
                eosToken: eosToken,
                tokenize: tokenize,
                piece: piece,
                evaluateRange: evaluateRange
            )
        )
    }
}

final class ZenzInferEngineContext {
    private let api: ZenzInferCAPI
    private let handle: OpaquePointer
    private var tokenBuffer: [UInt16]
    let dllPath: String
    let threads: Int
    let vocabSize: Int
    let contextSize: Int
    let eosToken: Int32

    fileprivate init(api: ZenzInferCAPI, handle: OpaquePointer, threads: Int) {
        self.api = api
        self.handle = handle
        self.dllPath = api.dllPath
        self.threads = threads
        self.vocabSize = api.vocabSize(handle)
        self.contextSize = api.contextSize(handle)
        self.eosToken = Int32(api.eosToken(handle))
        self.tokenBuffer = []
        self.tokenBuffer.reserveCapacity(self.contextSize)
    }

    deinit {
        api.close(handle)
    }

    func reset() {
        api.reset(handle)
    }

    func tokenize(_ text: String) -> [Int32] {
        let utf8Count = text.utf8.count
        if utf8Count == 0 {
            return []
        }
        let maxTokens = max(64, utf8Count + 8)
        var rawTokens = [UInt16](repeating: 0, count: maxTokens)
        var outCount = 0
        let err = text.withCString { cstr in
            rawTokens.withUnsafeMutableBufferPointer { buf in
                api.tokenize(handle, cstr, buf.baseAddress, maxTokens, &outCount)
            }
        }
        if err != nil {
            return []
        }
        var result: [Int32] = []
        result.reserveCapacity(outCount)
        for i in 0 ..< outCount {
            result.append(Int32(rawTokens[i]))
        }
        return result
    }

    /// Matches llama_token_to_piece(..., special: false): special tokens (< 4) return empty bytes.
    func tokenToPiece(_ token: Int32) -> [CChar] {
        guard token >= 4, token < vocabSize, let id = UInt16(exactly: token) else {
            return []
        }
        var bytesPtr: UnsafePointer<UInt8>?
        var len = 0
        let err = api.piece(handle, id, &bytesPtr, &len)
        guard err == nil, let bytesPtr, len > 0 else {
            return []
        }
        let buffer = UnsafeBufferPointer(start: bytesPtr, count: len)
        return buffer.map { CChar(bitPattern: $0) }
    }

    func evaluateRange(tokens: [Int32], startOffset: Int) -> UnsafeMutablePointer<Float>? {
        guard !tokens.isEmpty,
              tokens.count <= contextSize,
              startOffset >= 0,
              startOffset < tokens.count
        else {
            return nil
        }

        tokenBuffer.removeAll(keepingCapacity: true)
        for token in tokens {
            guard token >= 0, token < vocabSize, let id = UInt16(exactly: token) else {
                return nil
            }
            tokenBuffer.append(id)
        }

        var outLogits: UnsafePointer<Float>?
        var outRows = 0
        var outVocab = 0
        let err = tokenBuffer.withUnsafeBufferPointer { buf in
            api.evaluateRange(
                handle,
                buf.baseAddress,
                buf.count,
                startOffset,
                &outLogits,
                &outRows,
                &outVocab
            )
        }
        guard err == nil,
              let outLogits,
              outRows == tokens.count - startOffset,
              outVocab == vocabSize
        else {
            return nil
        }
        return UnsafeMutablePointer(mutating: outLogits)
    }
}

enum ZenzInferSelectionResult {
    case useZenzInfer(ZenzInferEngineContext)
    case useLlama
    case failedRequired(String)
}

enum ZenzInferBackendSelector {
    nonisolated(unsafe) private static let libraryCache = ZenzInferLibraryCache()

    static func resolvedThreadCount() -> Int {
        if let raw = ProcessInfo.processInfo.environment["AZOOKEY_ZENZINFER_THREADS"],
           let parsed = Int(raw.trimmingCharacters(in: .whitespacesAndNewlines)),
           parsed >= 1
        {
            return min(64, parsed)
        }
        // Reserve 2 logical processors for OS/UI/KKC foreground work (matching ZenzContext's llama rule),
        // and cap at 4 threads to avoid spin-pool contention during interactive typing.
        return min(4, max(1, ProcessInfo.processInfo.processorCount - 2))
    }

    static func select(path: String, gpuLayerCount: Int32) -> ZenzInferSelectionResult {
        let preference = ZenzEnginePreference.current()
        if preference == .forceLlama {
            return .useLlama
        }
        if gpuLayerCount > 0 {
            if preference == .forceZenzInfer {
                return .failedRequired("AZOOKEY_ZENZ_ENGINE=zenzinfer requested while gpuLayerCount=\(gpuLayerCount)")
            }
            return .useLlama
        }

        let api: ZenzInferCAPI
        switch libraryCache.resolve() {
        case .loaded(let resolved):
            api = resolved
        case .unavailable(let reason):
            return preference == .forceZenzInfer ? .failedRequired(reason) : .useLlama
        }

        let threads = resolvedThreadCount()
        var handle: OpaquePointer?
        let errPtr = path.withCString { cpath in
            api.open(cpath, threads, 0, &handle)
        }
        if let errPtr {
            let reason = String(cString: errPtr)
            return preference == .forceZenzInfer
                ? .failedRequired("zenz_open failed: \(reason)")
                : .useLlama
        }
        guard let handle else {
            return preference == .forceZenzInfer
                ? .failedRequired("zenz_open returned null handle")
                : .useLlama
        }

        return .useZenzInfer(ZenzInferEngineContext(api: api, handle: handle, threads: threads))
    }
}
#else
final class ZenzInferEngineContext {
    var dllPath: String { "" }
    var threads: Int { 0 }
    var vocabSize: Int { 0 }
    var contextSize: Int { 0 }
    var eosToken: Int32 { 0 }
    func reset() {}
    func tokenize(_ text: String) -> [Int32] { [] }
    func tokenToPiece(_ token: Int32) -> [CChar] { [] }
    func evaluateRange(tokens: [Int32], startOffset: Int) -> UnsafeMutablePointer<Float>? { nil }
}

enum ZenzInferSelectionResult {
    case useZenzInfer(ZenzInferEngineContext)
    case useLlama
    case failedRequired(String)
}

enum ZenzInferBackendSelector {
    static func select(path: String, gpuLayerCount: Int32) -> ZenzInferSelectionResult {
        ZenzEnginePreference.current() == .forceZenzInfer
            ? .failedRequired("ZenzInfer backend is only wired on Windows")
            : .useLlama
    }
}
#endif
