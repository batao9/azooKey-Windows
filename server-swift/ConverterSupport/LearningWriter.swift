// Compiled inside KanaKanjiConverterModule. Only the value-type learning trie
// crosses the queue boundary. No converter, session, or model is captured.
import Dispatch
import Foundation

struct LearningView: Sendable {
    var louds: LOUDS?
    var shards: [String: Data] = [:]
    var saving = TemporalLearningMemoryTrie()
    var pending = TemporalLearningMemoryTrie()

    static func load(_ directory: URL) throws -> Self {
        guard let louds = LOUDS.loadMemory(memoryURL: directory) else {
            throw CocoaError(.fileReadUnknown)
        }
        var result = Self(louds: louds)
        for offset in stride(from: 0, to: louds.nodeCount, by: LongTermLearningMemory.txtFileSplit) {
            let name = "memory\(offset / LongTermLearningMemory.txtFileSplit)"
            result.shards[name] = try Data(contentsOf: directory.appendingPathComponent(name + ".loudstxt3"))
        }
        return result
    }
}

// The serial queue owns publication and recovery. The lock only protects the
// timer and value swaps, never file access. A conversion pins one consistent
// generation of LOUDS, its indexed shards, and both temporary tries.
final class LearningWriter: @unchecked Sendable {
    private let queue = DispatchQueue(label: "azookey.learning", qos: .utility)
    private let timer: any DispatchSourceTimer
    private let lock = NSLock()
    private let directory: URL
    private let limit: Int
    private let chars: [Character: UInt8]
    private var view: LearningView
    private var first: DispatchTime?
    private var deadline: DispatchTime?
    private var retry: DispatchTime?
    // Queue only. Retrying a publication or a cache reload must not repeat a merge.
    private enum Step { case merge, publish, reload }
    private var step: Step = .merge

    init(directory: URL, limit: Int, chars: [Character: UInt8], recovering: Bool) {
        self.directory = directory
        self.limit = limit
        self.chars = chars
        view = LearningView()
        if recovering {
            // An older process left .pause. Its batch precedes any new edits.
            step = .publish
            retry = .now() + .seconds(5)
        } else if FileManager.default.fileExists(atPath: directory.appendingPathComponent("memory.louds").path) {
            do { view = try LearningView.load(directory) }
            catch {
                step = .reload
                retry = .now() + .seconds(5)
            }
        }
        timer = DispatchSource.makeTimerSource(queue: queue)
        timer.setEventHandler { [weak self] in self?.drain(force: false) }
        if let retry { timer.schedule(deadline: retry) }
        timer.resume()
    }

    deinit { timer.cancel() }

    func snapshot() -> LearningView { lock.withLock { view } }

    func update(_ body: (inout TemporalLearningMemoryTrie) -> Void) -> LearningView {
        lock.withLock {
            body(&view.pending)
            guard !view.pending.isEmpty else { return view }
            let now = DispatchTime.now()
            let start = first ?? now
            first = start
            let due = min(start + .seconds(60), now + .seconds(5))
            deadline = due
            timer.schedule(deadline: retry ?? due)
            return view
        }
    }

    func flush() -> Bool {
        queue.sync { drain(force: true) }
    }

    func cancelAndDrain() {
        queue.sync {
            lock.withLock {
                first = nil
                deadline = nil
                retry = nil
                timer.schedule(deadline: .distantFuture)
            }
        }
    }

    @discardableResult
    private func drain(force: Bool) -> Bool {
        while let batch = lock.withLock({ () -> TemporalLearningMemoryTrie? in
            guard let due = retry ?? deadline else { return nil }
            guard force || due <= .now() else {
                timer.schedule(deadline: due)
                return nil
            }
            if retry == nil {
                view.saving = view.pending
                view.pending = .init()
                first = nil
                deadline = nil
            }
            return view.saving
        }) {
            do {
                try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
                // After .pause is created, the staged files already contain
                // this batch. Finish publication without adding its counts twice.
                if step == .publish {
                    try LongTermLearningMemory.finishPublication(directoryURL: directory)
                } else if step == .merge {
                    try LongTermLearningMemory.merge(tempTrie: batch, directoryURL: directory,
                        maxMemoryCount: limit, char2UInt8: chars)
                }
                step = .reload
                var next = try LearningView.load(directory)
                step = .merge
                lock.withLock {
                    next.pending = view.pending
                    view = next
                    retry = nil
                    if let deadline { timer.schedule(deadline: deadline) }
                }
            } catch {
                if step == .merge && LongTermLearningMemory.memoryCollapsed(directoryURL: directory) {
                    step = .publish
                }
                lock.withLock {
                    let due = DispatchTime.now() + .seconds(5)
                    retry = due
                    timer.schedule(deadline: due)
                }
                return false
            }
        }
        return true
    }
}
