import Foundation
import KanaKanjiConverterModule

@MainActor func learningMemoryDirectoryURL(settingsPath: URL?) -> URL {
    if let settingsPath {
        return settingsPath
            .deletingLastPathComponent()
            .appendingPathComponent("LearningMemory", isDirectory: true)
    }

    return applicationDataDirectoryURL()
        .appendingPathComponent("LearningMemory", isDirectory: true)
}

private func normalizedLearningMode(_ mode: String?) -> String {
    (mode ?? "enabled")
        .trimmingCharacters(in: .whitespacesAndNewlines)
        .lowercased()
        .replacingOccurrences(of: "-", with: "_")
}

func learningType(for mode: String?) -> LearningType {
    switch normalizedLearningMode(mode) {
    case "read_only", "readonly", "no_new_learning":
        return .onlyOutput
    case "disabled":
        return .nothing
    default:
        return .inputAndOutput
    }
}

@MainActor func ensureLearningMemoryDirectoryIfNeeded() {
    guard serverState.currentLearningType != .nothing,
          let learningDirectoryURL = serverState.currentLearningMemoryDirectoryURL else {
        return
    }

    do {
        try FileManager.default.createDirectory(
            at: learningDirectoryURL,
            withIntermediateDirectories: true
        )
    } catch {
        serverLog(
            "WARN",
            "Failed to create learning memory directory \(learningDirectoryURL.path): \(error)"
        )
    }
}

@MainActor func resetLearningMemoryDirectory() -> Bool {
    guard let learningDirectoryURL = serverState.currentLearningMemoryDirectoryURL else {
        serverLog("WARN", "ResetLearningMemory: learning memory directory is not configured")
        return false
    }

    do {
        if FileManager.default.fileExists(atPath: learningDirectoryURL.path) {
            try FileManager.default.removeItem(at: learningDirectoryURL)
        }
        try FileManager.default.createDirectory(
            at: learningDirectoryURL,
            withIntermediateDirectories: true
        )
        return true
    } catch {
        serverLog(
            "WARN",
            "ResetLearningMemory: failed to reset directory \(learningDirectoryURL.path): \(error)"
        )
        return false
    }
}

struct LearningCandidateCache {
    private struct Batch {
        let firstId: UInt64
        let candidates: [Candidate]
        var consumedOffsets: Set<Int> = []
        var isProtected = false
    }

    private let maxBatchCount: Int
    private let maxSlotCount: Int
    private var batches: [Batch?]
    private var firstBatchIndex = 0
    private var nextCandidateId: UInt64 = 1
    private var idSpaceExhausted = false
    private(set) var slotCount = 0
    private(set) var batchCount = 0
    private(set) var protectedSlotCount = 0

    init(
        maxBatchCount: Int = maxLearningCandidateCacheBatchCount,
        maxSlotCount: Int = maxLearningCandidateCacheSlotCount
    ) {
        precondition(maxBatchCount > 0)
        precondition(maxSlotCount > 0)
        self.maxBatchCount = maxBatchCount
        self.maxSlotCount = maxSlotCount
        self.batches = Array(repeating: nil, count: maxBatchCount)
    }

    mutating func appendBatch(_ candidates: [Candidate]) -> UInt64? {
        guard !candidates.isEmpty, !idSpaceExhausted else {
            return nil
        }

        let availableBatchSlotCount = maxSlotCount - protectedSlotCount
        guard availableBatchSlotCount > 0 else {
            return nil
        }
        let retainedCandidates = if candidates.count > availableBatchSlotCount {
            Array(candidates.prefix(availableBatchSlotCount))
        } else {
            candidates
        }
        let candidateCount = UInt64(retainedCandidates.count)
        let (nextId, overflow) = nextCandidateId.addingReportingOverflow(candidateCount)
        if overflow {
            idSpaceExhausted = true
            return nil
        }

        while batchCount == maxBatchCount
            || slotCount > maxSlotCount - retainedCandidates.count
        {
            guard evictOldestUnprotectedBatch() else {
                return nil
            }
        }

        let firstId = nextCandidateId
        let insertionIndex = physicalIndex(forLogicalIndex: batchCount)
        batches[insertionIndex] = Batch(
            firstId: firstId,
            candidates: retainedCandidates
        )
        batchCount += 1
        slotCount += retainedCandidates.count
        nextCandidateId = nextId
        return firstId
    }

    func candidateId(at index: Int, batchFirstId: UInt64) -> UInt64 {
        guard index >= 0,
              batchCount > 0,
              let batch = batches[physicalIndex(forLogicalIndex: batchCount - 1)],
              batch.firstId == batchFirstId,
              index < batch.candidates.count else {
            return 0
        }

        return batchFirstId + UInt64(index)
    }

    mutating func pin(_ candidateId: UInt64) -> Bool {
        guard candidateId > 0 else {
            return false
        }
        guard let location = candidateLocation(for: candidateId),
              !batches[location.batchIndex]!.consumedOffsets.contains(location.candidateIndex)
        else {
            return false
        }
        if batches[location.batchIndex]!.isProtected {
            return true
        }

        // A client snapshot can later select any candidate from this batch.
        // Protect the complete batch so every issued nonzero ID stays valid.
        let candidateCount = batches[location.batchIndex]!.candidates.count
        batches[location.batchIndex]!.isProtected = true
        protectedSlotCount += candidateCount
        return true
    }

    mutating func consume(_ candidateId: UInt64) -> Candidate? {
        guard candidateId > 0 else {
            return nil
        }
        guard let location = candidateLocation(for: candidateId) else {
            return nil
        }
        guard batches[location.batchIndex]!.consumedOffsets
            .insert(location.candidateIndex).inserted else {
            return nil
        }

        return batches[location.batchIndex]!.candidates[location.candidateIndex]
    }

    mutating func removeAll() {
        for index in batches.indices {
            batches[index] = nil
        }
        firstBatchIndex = 0
        batchCount = 0
        slotCount = 0
        protectedSlotCount = 0
    }

    mutating func removeAllPins() {
        guard protectedSlotCount > 0 else {
            return
        }
        for logicalIndex in 0..<batchCount {
            batches[physicalIndex(forLogicalIndex: logicalIndex)]!.isProtected = false
        }
        protectedSlotCount = 0
    }

    private func physicalIndex(forLogicalIndex logicalIndex: Int) -> Int {
        (firstBatchIndex + logicalIndex) % maxBatchCount
    }

    private func candidateLocation(
        for candidateId: UInt64
    ) -> (batchIndex: Int, candidateIndex: Int)? {
        var lowerBound = 0
        var upperBound = batchCount
        while lowerBound < upperBound {
            let middle = lowerBound + (upperBound - lowerBound) / 2
            let batch = batches[physicalIndex(forLogicalIndex: middle)]!
            if batch.firstId <= candidateId {
                lowerBound = middle + 1
            } else {
                upperBound = middle
            }
        }

        guard lowerBound > 0 else {
            return nil
        }
        let batchIndex = physicalIndex(forLogicalIndex: lowerBound - 1)
        let batch = batches[batchIndex]!
        let offset = candidateId - batch.firstId
        guard offset < UInt64(batch.candidates.count) else {
            return nil
        }
        return (batchIndex, Int(offset))
    }

    private mutating func evictOldestUnprotectedBatch() -> Bool {
        guard batchCount > 0 else {
            return false
        }

        var victimLogicalIndex: Int?
        for logicalIndex in 0..<batchCount {
            let batchIndex = physicalIndex(forLogicalIndex: logicalIndex)
            if !batches[batchIndex]!.isProtected {
                victimLogicalIndex = logicalIndex
                break
            }
        }
        guard let victimLogicalIndex else {
            return false
        }

        let victimBatchIndex = physicalIndex(forLogicalIndex: victimLogicalIndex)
        slotCount -= batches[victimBatchIndex]!.candidates.count
        if victimLogicalIndex == 0 {
            batches[victimBatchIndex] = nil
            firstBatchIndex = (firstBatchIndex + 1) % maxBatchCount
        } else {
            for logicalIndex in victimLogicalIndex..<(batchCount - 1) {
                let destination = physicalIndex(forLogicalIndex: logicalIndex)
                let source = physicalIndex(forLogicalIndex: logicalIndex + 1)
                batches[destination] = batches[source]
            }
            batches[physicalIndex(forLogicalIndex: batchCount - 1)] = nil
        }
        batchCount -= 1
        return true
    }
}

@MainActor func clearLearningCandidateCache() {
    serverState.learningCandidateCache.removeAll()
}

@MainActor func cacheLearningCandidates(_ candidates: [Candidate]) -> UInt64? {
    guard serverState.currentLearningType == .inputAndOutput else {
        return nil
    }

    return serverState.learningCandidateCache.appendBatch(
        disableLearningForKeyboardTypoCorrectionCandidates(
            candidates,
            experimentalTypoCorrectionEnabled:
                (serverState.config["experimentalTypoCorrection"] as? Bool) ?? false
        )
    )
}

@MainActor func learningCandidateId(at index: Int, batchFirstId: UInt64?) -> UInt64 {
    guard let batchFirstId else {
        return 0
    }

    return serverState.learningCandidateCache.candidateId(at: index, batchFirstId: batchFirstId)
}

@MainActor func consumeLearningCandidate(_ candidateId: UInt64) -> Candidate? {
    serverState.learningCandidateCache.consume(candidateId)
}

@_silgen_name("PinLearningCandidate")
@MainActor public func pin_learning_candidate(candidateId: UInt64) -> Bool {
    serverState.learningCandidateCache.pin(candidateId)
}

// Client-side future snapshots do not have matching server composition
// snapshots. The first subsequent composition edit invalidates those futures,
// so release their selected candidates without adding another IPC round trip.
@MainActor func discardPinnedLearningCandidatesBeforeCompositionEdit() {
    guard serverState.composingTextSnapshots.isEmpty,
          serverState.learningCandidateCache.protectedSlotCount > 0 else {
        return
    }
    serverState.learningCandidateCache.removeAllPins()
}

private func normalizedLearningRuby(_ ruby: String) -> String {
    ruby.unicodeScalars.reduce(into: "") { normalized, scalar in
        let value = scalar.value
        let normalizedValue = switch value {
        case 0x3041...0x3096, 0x309D...0x309F:
            value + 0x60
        default:
            value
        }
        normalized.unicodeScalars.append(UnicodeScalar(normalizedValue)!)
    }
}

private func learningCandidateRuby(_ candidate: Candidate) -> String {
    normalizedLearningRuby(candidate.data.reduce(into: "") { $0 += $1.ruby })
}

private func learningCandidateOutput(_ candidate: Candidate) -> String {
    candidate.data.reduce(into: "") { $0 += $1.word }
}

final class LearningSelectionOverridesWriter: @unchecked Sendable {
    private struct PendingWrite {
        let generation: UInt64
        let url: URL
        let snapshot: [String: String]
        let requestId: UInt64
    }

    private let queue = DispatchQueue(
        label: "azookey.server.selection-overrides-write",
        qos: .utility
    )
    private let lock = NSLock()
    private var generation: UInt64 = 0
    private var pendingWorkItem: DispatchWorkItem?
    private var pendingWrite: PendingWrite?
    private var completedWrites = 0
    private var skippedStaleWrites = 0
    private var lastWriteFailed = false

    var completedWriteCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return completedWrites
    }

    var skippedStaleWriteCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return skippedStaleWrites
    }

    var hasPendingWrite: Bool {
        lock.lock()
        defer { lock.unlock() }
        return pendingWrite != nil
    }

    var needsRetryAfterWriteFailure: Bool {
        lock.lock()
        defer { lock.unlock() }
        return lastWriteFailed
    }

    func resetCountersForTesting() {
        lock.lock()
        completedWrites = 0
        skippedStaleWrites = 0
        lastWriteFailed = false
        lock.unlock()
    }

    func schedule(
        snapshot: [String: String],
        to url: URL,
        requestId: UInt64,
        delay: TimeInterval
    ) {
        let workItem: DispatchWorkItem
        lock.lock()
        generation &+= 1
        let targetGeneration = generation
        pendingWorkItem?.cancel()
        pendingWrite = PendingWrite(
            generation: targetGeneration,
            url: url,
            snapshot: snapshot,
            requestId: requestId
        )
        workItem = DispatchWorkItem { [weak self] in
            self?.performScheduledWrite(expectedGeneration: targetGeneration)
        }
        pendingWorkItem = workItem
        lock.unlock()

        if delay <= 0 {
            queue.async(execute: workItem)
        } else {
            queue.asyncAfter(deadline: .now() + delay, execute: workItem)
        }
    }

    func flush() {
        lock.lock()
        pendingWorkItem?.cancel()
        pendingWorkItem = nil
        let payload = pendingWrite
        pendingWrite = nil
        lock.unlock()

        queue.sync {
            guard let payload else {
                return
            }
            lock.lock()
            let isCurrent = generation == payload.generation
            if !isCurrent {
                skippedStaleWrites += 1
            }
            lock.unlock()
            guard isCurrent else {
                return
            }
            writeSnapshot(payload)
        }
    }

    func cancelAndDrain() {
        lock.lock()
        generation &+= 1
        pendingWorkItem?.cancel()
        pendingWorkItem = nil
        pendingWrite = nil
        lock.unlock()

        queue.sync {}

        lock.lock()
        lastWriteFailed = false
        lock.unlock()
    }

    private func performScheduledWrite(expectedGeneration: UInt64) {
        lock.lock()
        guard generation == expectedGeneration,
              let payload = pendingWrite,
              payload.generation == expectedGeneration else {
            skippedStaleWrites += 1
            lock.unlock()
            return
        }
        pendingWrite = nil
        pendingWorkItem = nil
        lock.unlock()

        writeSnapshot(payload)
    }

    private func writeSnapshot(_ payload: PendingWrite) {
        do {
            let directoryURL = payload.url.deletingLastPathComponent()
            try FileManager.default.createDirectory(
                at: directoryURL,
                withIntermediateDirectories: true
            )
            let encoder = JSONEncoder()
            encoder.outputFormatting = [.sortedKeys]
            let data = try encoder.encode(payload.snapshot)
            try data.write(to: payload.url, options: .atomic)
            lock.lock()
            completedWrites += 1
            lastWriteFailed = false
            lock.unlock()
        } catch {
            lock.lock()
            lastWriteFailed = true
            lock.unlock()
            serverLog(
                requestId: payload.requestId,
                "WARN",
                "Failed to save learning selection overrides at \(payload.url.path): \(error)"
            )
        }
    }
}

let learningSelectionOverridesWriter = LearningSelectionOverridesWriter()

@MainActor private func learningSelectionOverridesURL() -> URL? {
    serverState.currentLearningMemoryDirectoryURL?.appendingPathComponent(
        learningSelectionOverridesFilename,
        isDirectory: false
    )
}

@MainActor func loadLearningSelectionOverrides() {
    learningSelectionOverridesWriter.flush()
    guard serverState.currentLearningType != .nothing,
          let overridesURL = learningSelectionOverridesURL() else {
        serverState.learningSelectionOverrides.removeAll(keepingCapacity: false)
        return
    }

    guard FileManager.default.fileExists(atPath: overridesURL.path) else {
        serverState.learningSelectionOverrides.removeAll(keepingCapacity: false)
        return
    }

    do {
        let data = try Data(contentsOf: overridesURL)
        let decoded = try JSONDecoder().decode([String: String].self, from: data)
        serverState.learningSelectionOverrides = Dictionary(
            uniqueKeysWithValues: decoded.prefix(maxLearningSelectionOverrideCount).map {
                ($0.key, $0.value)
            }
        )
    } catch {
        serverState.learningSelectionOverrides.removeAll(keepingCapacity: false)
        serverLog(
            "WARN",
            "Failed to load learning selection overrides at \(overridesURL.path): \(error)"
        )
    }
}

@MainActor func saveLearningSelectionOverrides() {
    guard let overridesURL = learningSelectionOverridesURL() else {
        return
    }

    learningSelectionOverridesWriter.schedule(
        snapshot: serverState.learningSelectionOverrides,
        to: overridesURL,
        requestId: serverState.currentRequestId,
        delay: serverState.learningSelectionOverridesSaveDebounceSeconds
    )
}

@MainActor func updateLearningSelectionOverride(_ candidate: Candidate) -> Bool {
    guard candidate.isLearningTarget else {
        return false
    }

    let ruby = learningCandidateRuby(candidate)
    let output = learningCandidateOutput(candidate)
    guard !ruby.isEmpty, !output.isEmpty else {
        return false
    }

    if serverState.learningSelectionOverrides[ruby] == output {
        return learningSelectionOverridesWriter.needsRetryAfterWriteFailure
    }

    if serverState.learningSelectionOverrides[ruby] == nil,
       serverState.learningSelectionOverrides.count >= maxLearningSelectionOverrideCount,
       let evictedRuby = serverState.learningSelectionOverrides.keys.first {
        serverState.learningSelectionOverrides.removeValue(forKey: evictedRuby)
    }
    serverState.learningSelectionOverrides[ruby] = output
    return true
}

@MainActor func recordLearningSelectionOverride(_ candidate: Candidate) {
    guard updateLearningSelectionOverride(candidate) else {
        return
    }
    saveLearningSelectionOverrides()
}

@MainActor func prioritizeLearningSelectionOverrides<Element>(
    _ elements: [Element],
    ruby: String,
    candidate: (Element) -> Candidate
) -> [Element] {
    let normalizedRuby = normalizedLearningRuby(ruby)
    guard serverState.currentLearningType != .nothing,
          let preferredOutput = serverState.learningSelectionOverrides[normalizedRuby],
          elements.count > 1 else {
        return elements
    }

    var firstIndex: Int?
    var preferredIndex: Int?
    for (index, element) in elements.enumerated() {
        let value = candidate(element)
        guard learningCandidateRuby(value) == normalizedRuby else {
            continue
        }
        if firstIndex == nil {
            firstIndex = index
        }
        if preferredOutput == learningCandidateOutput(value) {
            preferredIndex = index
            break
        }
    }

    guard let firstIndex, let preferredIndex, firstIndex != preferredIndex else {
        return elements
    }
    var prioritized = elements
    prioritized.swapAt(firstIndex, preferredIndex)
    return prioritized
}
