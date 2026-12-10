import Foundation
import KanaKanjiConverterModule
import ffi

@_silgen_name("GetComposedText")
@MainActor public func get_composed_text(lengthPtr: UnsafeMutablePointer<CInt>) -> UnsafeMutablePointer<UnsafeMutablePointer<FFICandidate>?> {
    get_composed_text_impl(lengthPtr: lengthPtr, allowZenzai: true)
}

@_silgen_name("GetComposedTextForReconversion")
@MainActor public func get_composed_text_for_reconversion(lengthPtr: UnsafeMutablePointer<CInt>) -> UnsafeMutablePointer<UnsafeMutablePointer<FFICandidate>?> {
    get_composed_text_impl(lengthPtr: lengthPtr, allowZenzai: false)
}

@MainActor private func get_composed_text_impl(
    lengthPtr: UnsafeMutablePointer<CInt>,
    allowZenzai: Bool
) -> UnsafeMutablePointer<UnsafeMutablePointer<FFICandidate>?> {
    let performanceEnabled = serverLogCallbacks.isPerformanceLogEnabled()
    let functionStart = performanceEnabled ? performanceNow() : 0
    let originalHiragana = serverState.composingText.convertTarget
    let contextString = (serverState.config["context"] as? String) ?? ""
    let runtimeZenzaiEnabled = allowZenzai && currentRuntimeZenzaiEnabled()
    let previewState = makeCandidatePreviewComposingText(from: serverState.composingText)
    let previewComposingText = previewState.composingText
    let previewHiragana = previewComposingText.convertTarget
    let useZenzai = effectiveZenzaiEnabledForCandidates(
        isConfigured: runtimeZenzaiEnabled,
        inputCount: serverState.composingText.input.count,
        hiraganaCount: originalHiragana.count
    )
    var cachedDiagnosticDetails: String?
    func diagnosticDetails() -> String {
        if let cachedDiagnosticDetails {
            return cachedDiagnosticDetails
        }
        let built = zenzaiDiagnosticDetails(
            snapshot: zenzaiDiagnosticSnapshot(),
            contextLength: contextString.count,
            inputCount: serverState.composingText.input.count,
            hiraganaLength: originalHiragana.count,
            previewHiraganaLength: previewHiragana.count,
            useZenzai: useZenzai,
            syntheticEndOfText: previewState.syntheticEndOfText
        )
        cachedDiagnosticDetails = built
        return built
    }
    serverLog(
        "DEBUG",
        "GetComposedText: start \(diagnosticDetails())"
    )
    if let cacheHit = matchPendingConsonantPrefixCache(
        composingText: serverState.composingText,
        previewState: previewState,
        contextString: contextString,
        allowZenzai: allowZenzai,
        useZenzai: useZenzai
    ) {
        hotPathDiagnostics.pendingConsonantPrefixCacheHitCount += 1
        if performanceEnabled {
            performanceLog(
                operation: "get_composed_text",
                stage: "prepare_request",
                elapsedMs: elapsedPerformanceMilliseconds(since: functionStart),
                details: "cache_hit=pending_consonant;pending_suffix_len=\(cacheHit.pendingSuffix.count);\(diagnosticDetails())"
            )
            performanceLog(
                operation: "get_composed_text",
                stage: "request_candidates",
                elapsedMs: 0,
                details: "candidate_count=\(cacheHit.entry.candidates.count);normal_nbest_candidate_count=0;hybrid_supplement=false;cache_hit=pending_consonant;pending_suffix_len=\(cacheHit.pendingSuffix.count);\(diagnosticDetails())"
            )
        }
        let buildStart = performanceEnabled ? performanceNow() : 0
        let partialCandidates = cacheHit.entry.candidates.compactMap {
            $0.remainingConvertTarget.isEmpty ? nil : $0.candidate
        }
        let partialBatchFirstId = cacheLearningCandidates(partialCandidates)
        var partialIndex = 0
        var result: [FFICandidate] = []
        result.reserveCapacity(cacheHit.entry.candidates.count)
        let fullInputCount = Int32(serverState.composingText.input.count)
        let pendingSuffix = cacheHit.pendingSuffix

        for (index, cached) in cacheHit.entry.candidates.enumerated() {
            let isFullSpan = cached.remainingConvertTarget.isEmpty
            let text = _strdup(isFullSpan ? (cached.text + pendingSuffix) : cached.text)
            let subtext = _strdup(isFullSpan ? "" : (cached.remainingConvertTarget + pendingSuffix))
            let hiragana = index == 0 ? _strdup(previewHiragana) : nil
            let correspondingCount = isFullSpan ? fullInputCount : Int32(cached.correspondingCount)
            let candidateId: UInt64
            if isFullSpan {
                // Do not learn synthesized strings with unfinished trailing romaji consonants.
                candidateId = 0
            } else {
                candidateId = learningCandidateId(at: partialIndex, batchFirstId: partialBatchFirstId)
                partialIndex += 1
            }
            result.append(
                FFICandidate(
                    text: text,
                    subtext: subtext,
                    hiragana: hiragana,
                    correspondingCount: correspondingCount,
                    candidateId: candidateId
                )
            )
        }

        lengthPtr.pointee = CInt(result.count)
        let listPointer = to_list_pointer(result)
        if performanceEnabled {
            let stringAllocationCount = result.isEmpty ? 0 : result.count * 2 + 1
            performanceLog(
                operation: "get_composed_text",
                stage: "build_ffi_candidates_total",
                elapsedMs: elapsedPerformanceMilliseconds(since: buildStart),
                details: "candidate_count=\(result.count);cache_hit=pending_consonant;pending_suffix_len=\(pendingSuffix.count);string_allocations=\(stringAllocationCount);learning_cache_batches=\(serverState.learningCandidateCache.batchCount);learning_cache_slots=\(serverState.learningCandidateCache.slotCount);learning_cache_protected_slots=\(serverState.learningCandidateCache.protectedSlotCount);\(diagnosticDetails())"
            )
        }
        serverLog(
            "DEBUG",
            "GetComposedText: pending consonant cache hit candidateCount=\(result.count) pendingSuffixLen=\(pendingSuffix.count) \(diagnosticDetails())"
        )
        return listPointer
    }

    let options = getOptions(
        context: contextString,
        zenzaiEnabled: useZenzai,
        requestRichCandidates: serverRuntimeRequestRichCandidates
    )
    candidateCrashTrace(
        useZenzai: useZenzai,
        operation: "GetComposedText",
        stage: "requestCandidates",
        state: "begin",
        details: diagnosticDetails()
    )
    serverLog("DEBUG", "GetComposedText: requestCandidates begin \(diagnosticDetails())")
    if performanceEnabled {
        performanceLog(
            operation: "get_composed_text",
            stage: "prepare_request",
            elapsedMs: elapsedPerformanceMilliseconds(since: functionStart),
            details: diagnosticDetails()
        )
    }
    let requestStart = performanceEnabled ? performanceNow() : 0
    let hybridConverted = requestCandidatesWithOptionalNormalNBestSupplement(
        inputData: previewComposingText,
        options: options,
        useZenzai: useZenzai
    )
    let converted = hybridConverted.primary
    let normalNBestConverted = hybridConverted.normalNBestSupplement
    if performanceEnabled {
        let requestMs = elapsedPerformanceMilliseconds(since: requestStart)
        performanceLog(
            operation: "get_composed_text",
            stage: "request_candidates",
            elapsedMs: requestMs,
            details: "candidate_count=\(converted.mainResults.count);normal_nbest_candidate_count=\(normalNBestConverted?.mainResults.count ?? 0);hybrid_supplement=\(normalNBestConverted != nil);\(diagnosticDetails())"
        )
    }
    serverLog("DEBUG", "GetComposedText: requestCandidates returned candidateCount=\(converted.mainResults.count) \(diagnosticDetails())")
    let previewHiraganaCount = previewHiragana.count
    let mainCandidates: [Candidate]
    let precomputedDisplayTexts: [String]?
    if let normalNBestConverted {
        let mergeStart = performanceEnabled ? performanceNow() : 0
        let merged = mergeZenzaiMainResultsWithNormalNBestWithDisplayText(
            zenzaiResults: converted.mainResults,
            normalNBestResults: normalNBestConverted.mainResults,
            hiragana: previewHiragana,
            hiraganaCount: previewHiraganaCount
        )
        let prioritized = prioritizeAutomaticKeyboardTypoCandidates(
            prioritizeLearningSelectionOverrides(merged, ruby: previewHiragana) { $0.candidate },
            hiragana: previewHiragana
        ) { $0.candidate }
        mainCandidates = prioritized.map(\.candidate)
        precomputedDisplayTexts = prioritized.map(\.displayText)
        if performanceEnabled {
            performanceLog(
                operation: "get_composed_text",
                stage: "merge_candidates",
                elapsedMs: elapsedPerformanceMilliseconds(since: mergeStart),
                details: "candidate_count=\(mainCandidates.count);zenzai_candidate_count=\(converted.mainResults.count);normal_nbest_candidate_count=\(normalNBestConverted.mainResults.count);\(diagnosticDetails())"
            )
        }
        serverLog(
            "DEBUG",
            "GetComposedText: merged Zenzai candidates candidateCount=\(mainCandidates.count) zenzaiCandidateCount=\(converted.mainResults.count) normalNBestCandidateCount=\(normalNBestConverted.mainResults.count) \(diagnosticDetails())"
        )
    } else {
        mainCandidates = prioritizeAutomaticKeyboardTypoCandidates(
            prioritizeLearningSelectionOverrides(converted.mainResults, ruby: previewHiragana) { $0 },
            hiragana: previewHiragana
        ) { $0 }
        precomputedDisplayTexts = nil
    }
    let buildStart = performanceEnabled ? performanceNow() : 0
    var constructCandidateStringMs = 0
    var resolveCandidateCompositionMs = 0
    var strdupCandidatesMs = 0
    var resolutionCache: [String: CandidateDisplayResolution] = [:]
    var result: [FFICandidate] = []
    result.reserveCapacity(mainCandidates.count)
    let learningCandidateBatchFirstId = cacheLearningCandidates(mainCandidates)

    let shouldStorePrefixCache = canStorePendingConsonantPrefixCache(
        composingText: serverState.composingText,
        previewHiragana: previewHiragana,
        allowZenzai: allowZenzai,
        useZenzai: useZenzai
    )
    var cachedPrefixCandidates: [CachedPrefixCandidate] = []
    if shouldStorePrefixCache {
        cachedPrefixCandidates.reserveCapacity(mainCandidates.count)
    }

    for i in 0..<mainCandidates.count {
        let candidate = mainCandidates[i]

        let candidateText: String
        if let precomputedDisplayTexts {
            candidateText = precomputedDisplayTexts[i]
        } else {
            let constructStart = performanceEnabled ? performanceNow() : 0
            candidateText = constructCandidateString(
                candidate: candidate,
                hiragana: previewHiragana,
                hiraganaCount: previewHiraganaCount
            )
            if performanceEnabled {
                constructCandidateStringMs += elapsedPerformanceMilliseconds(since: constructStart)
            }
        }

        let resolveStart = performanceEnabled ? performanceNow() : 0
        let resolvedCandidate = resolveCandidateCompositionForDisplay(
            originalComposingText: serverState.composingText,
            previewComposingText: previewComposingText,
            candidateComposingCount: candidate.composingCount,
            resolutionCache: &resolutionCache
        )
        if performanceEnabled {
            resolveCandidateCompositionMs += elapsedPerformanceMilliseconds(since: resolveStart)
        }
        let correspondingCount = resolvedCandidate.correspondingCount
        if shouldStorePrefixCache {
            cachedPrefixCandidates.append(
                CachedPrefixCandidate(
                    text: candidateText,
                    remainingConvertTarget: resolvedCandidate.remainingConvertTarget,
                    correspondingCount: correspondingCount,
                    candidate: candidate
                )
            )
        }

        let strdupStart = performanceEnabled ? performanceNow() : 0
        let text = _strdup(candidateText)
        let subtext = _strdup(resolvedCandidate.remainingConvertTarget)
        let hiragana = i == 0 ? _strdup(previewHiragana) : nil
        if performanceEnabled {
            strdupCandidatesMs += elapsedPerformanceMilliseconds(since: strdupStart)
        }

        result.append(
            FFICandidate(
                text: text,
                subtext: subtext,
                hiragana: hiragana,
                correspondingCount: Int32(correspondingCount),
                candidateId: learningCandidateId(at: i, batchFirstId: learningCandidateBatchFirstId)
            )
        )
    }

    if shouldStorePrefixCache && !cachedPrefixCandidates.isEmpty {
        serverState.pendingConsonantPrefixCache = PendingConsonantPrefixCacheEntry(
            key: makePendingConsonantPrefixCacheKey(
                prefixConvertTarget: previewHiragana,
                prefixInputCount: serverState.composingText.input.count,
                contextString: contextString
            ),
            candidates: cachedPrefixCandidates
        )
        hotPathDiagnostics.pendingConsonantPrefixCacheStoreCount += 1
    } else {
        serverState.pendingConsonantPrefixCache = nil
    }

    lengthPtr.pointee = CInt(result.count)
    let listPointer = to_list_pointer(result)
    if performanceEnabled {
        let stringAllocationCount = result.isEmpty ? 0 : result.count * 2 + 1
        performanceLog(
            operation: "get_composed_text",
            stage: "construct_candidate_string",
            elapsedMs: constructCandidateStringMs,
            details: "candidate_count=\(result.count);main_candidate_count=\(mainCandidates.count);zenzai_candidate_count=\(converted.mainResults.count);normal_nbest_candidate_count=\(normalNBestConverted?.mainResults.count ?? 0);\(diagnosticDetails())"
        )
        performanceLog(
            operation: "get_composed_text",
            stage: "resolve_candidate_composition",
            elapsedMs: resolveCandidateCompositionMs,
            details: "candidate_count=\(result.count);cache_entries=\(resolutionCache.count);\(diagnosticDetails())"
        )
        performanceLog(
            operation: "get_composed_text",
            stage: "strdup_candidates",
            elapsedMs: strdupCandidatesMs,
            details: "candidate_count=\(result.count);string_allocations=\(stringAllocationCount);\(diagnosticDetails())"
        )
        performanceLog(
            operation: "get_composed_text",
            stage: "build_ffi_candidates_total",
            elapsedMs: elapsedPerformanceMilliseconds(since: buildStart),
            details: "candidate_count=\(result.count);main_candidate_count=\(mainCandidates.count);zenzai_candidate_count=\(converted.mainResults.count);normal_nbest_candidate_count=\(normalNBestConverted?.mainResults.count ?? 0);cache_entries=\(resolutionCache.count);string_allocations=\(stringAllocationCount);learning_cache_batches=\(serverState.learningCandidateCache.batchCount);learning_cache_slots=\(serverState.learningCandidateCache.slotCount);learning_cache_protected_slots=\(serverState.learningCandidateCache.protectedSlotCount);\(diagnosticDetails())"
        )
    }
    candidateCrashTrace(
        useZenzai: useZenzai,
        operation: "GetComposedText",
        stage: "requestCandidates",
        state: "completed",
        details: "candidate_count=\(result.count);main_candidate_count=\(mainCandidates.count);zenzai_candidate_count=\(converted.mainResults.count);normal_nbest_candidate_count=\(normalNBestConverted?.mainResults.count ?? 0);\(diagnosticDetails())"
    )
    serverLog("DEBUG", "GetComposedText: postprocessCandidates completed candidateCount=\(result.count) mainCandidateCount=\(mainCandidates.count) zenzaiCandidateCount=\(converted.mainResults.count) normalNBestCandidateCount=\(normalNBestConverted?.mainResults.count ?? 0) \(diagnosticDetails())")
    serverLog("DEBUG", "GetComposedText: completed candidateCount=\(result.count) \(diagnosticDetails())")

    return listPointer
}

@_silgen_name("GetComposedTextForCursorPrefix")
@MainActor public func get_composed_text_for_cursor_prefix(
    requiredInputCount: Int32,
    lengthPtr: UnsafeMutablePointer<CInt>
) -> UnsafeMutablePointer<UnsafeMutablePointer<FFICandidate>?> {
    getComposedTextForCursorPrefix(requiredInputCount: requiredInputCount, lengthPtr: lengthPtr)
}

@_silgen_name("RefreshComposedTextForInputCount")
@MainActor public func refresh_composed_text_for_input_count(
    requiredInputCount: Int32,
    lengthPtr: UnsafeMutablePointer<CInt>
) -> UnsafeMutablePointer<UnsafeMutablePointer<FFICandidate>?> {
    guard requiredInputCount > 0, Int(requiredInputCount) <= serverState.composingText.input.count else {
        lengthPtr.pointee = 0
        return to_list_pointer([])
    }
    let saved = serverState.composingText
    defer { serverState.composingText = saved }
    let prefix = makeCursorPrefixExactClauseComposingText(prefixComposingText: saved, correspondingCount: Int(requiredInputCount))
    _ = serverState.composingText.moveCursorFromCursorPosition(count: prefix.convertTarget.count - serverState.composingText.convertTargetCursorPosition)
    return getComposedTextForCursorPrefix(requiredInputCount: requiredInputCount, lengthPtr: lengthPtr)
}

@MainActor private func getComposedTextForCursorPrefix(
    requiredInputCount: Int32,
    lengthPtr: UnsafeMutablePointer<CInt>
) -> UnsafeMutablePointer<UnsafeMutablePointer<FFICandidate>?> {
    invalidatePendingConsonantPrefixCache()
    let performanceEnabled = serverLogCallbacks.isPerformanceLogEnabled()
    let functionStart = performanceEnabled ? performanceNow() : 0
    let hiragana = serverState.composingText.convertTarget
    let suffixAfterCursor = String(hiragana.dropFirst(serverState.composingText.convertTargetCursorPosition))
    let prefixComposingText = serverState.composingText.prefixToCursorPosition()
    let requiredBoundary = requiredInputCount >= 0 ? Int(requiredInputCount) : nil
    if let requiredBoundary, requiredBoundary != prefixComposingText.input.count {
        lengthPtr.pointee = 0
        serverLog(
            "ERROR",
            "GetComposedTextForCursorPrefix: skipped reason=required_boundary_mismatch requiredInputCount=\(requiredBoundary) actualInputCount=\(prefixComposingText.input.count)"
        )
        return to_list_pointer([])
    }
    let previewState = makeCandidatePreviewComposingTextForCursorPrefix(
        prefixComposingText: prefixComposingText,
        suffixAfterCursor: suffixAfterCursor
    )
    let previewPrefixComposingText = previewState.composingText
    let prefixHiragana = prefixComposingText.convertTarget
    let previewPrefixHiragana = previewPrefixComposingText.convertTarget
    let contextString = (serverState.config["context"] as? String) ?? ""
    let runtimeZenzaiEnabled = currentRuntimeZenzaiEnabled()
    let useZenzai = effectiveZenzaiEnabledForCandidates(
        isConfigured: runtimeZenzaiEnabled,
        inputCount: prefixComposingText.input.count,
        hiraganaCount: prefixHiragana.count
    )
    var cachedDiagnosticDetails: String?
    func diagnosticDetails() -> String {
        if let cachedDiagnosticDetails {
            return cachedDiagnosticDetails
        }
        let built = zenzaiDiagnosticDetails(
            snapshot: zenzaiDiagnosticSnapshot(),
            contextLength: contextString.count,
            inputCount: prefixComposingText.input.count,
            hiraganaLength: prefixHiragana.count,
            previewHiraganaLength: previewPrefixHiragana.count,
            useZenzai: useZenzai,
            syntheticEndOfText: previewState.syntheticEndOfText
        )
        cachedDiagnosticDetails = built
        return built
    }
    serverLog(
        "DEBUG",
        "GetComposedTextForCursorPrefix: start suffix_len=\(suffixAfterCursor.count);\(diagnosticDetails())"
    )
    let options = getOptions(
        context: contextString,
        zenzaiEnabled: useZenzai,
        requestRichCandidates: serverRuntimeRequestRichCandidates
    )
    candidateCrashTrace(
        useZenzai: useZenzai,
        operation: "GetComposedTextForCursorPrefix",
        stage: "requestCandidates",
        state: "begin",
        details: "suffix_len=\(suffixAfterCursor.count);\(diagnosticDetails())"
    )
    serverLog("DEBUG", "GetComposedTextForCursorPrefix: requestCandidates begin suffix_len=\(suffixAfterCursor.count);\(diagnosticDetails())")
    if performanceEnabled {
        performanceLog(
            operation: "get_composed_text_for_cursor_prefix",
            stage: "prepare_request",
            elapsedMs: elapsedPerformanceMilliseconds(since: functionStart),
            details: "suffix_len=\(suffixAfterCursor.count);\(diagnosticDetails())"
        )
    }
    let totalStart = performanceEnabled ? performanceNow() : 0
    let requestStart = performanceEnabled ? performanceNow() : 0
    let hybridConverted = requestCandidatesWithOptionalNormalNBestSupplement(
        inputData: previewPrefixComposingText,
        options: options,
        useZenzai: useZenzai
    )
    let converted = hybridConverted.primary
    let normalNBestConverted = hybridConverted.normalNBestSupplement
    if performanceEnabled {
        let requestMs = elapsedPerformanceMilliseconds(since: requestStart)
        performanceLog(
            operation: "get_composed_text_for_cursor_prefix",
            stage: "request_candidates",
            elapsedMs: requestMs,
            details: "first_clause_candidate_count=\(converted.firstClauseResults.count);main_candidate_count=\(converted.mainResults.count);normal_nbest_candidate_count=\(normalNBestConverted?.mainResults.count ?? 0);hybrid_supplement=\(normalNBestConverted != nil);suffix_len=\(suffixAfterCursor.count);\(diagnosticDetails())"
        )
    }
    serverLog("DEBUG", "GetComposedTextForCursorPrefix: requestCandidates returned firstClauseCandidateCount=\(converted.firstClauseResults.count) mainCandidateCount=\(converted.mainResults.count) suffix_len=\(suffixAfterCursor.count);\(diagnosticDetails())")
    let cursorPrefixMainResults = normalNBestConverted.map {
        mergeZenzaiMainResultsWithNormalNBest(
            zenzaiResults: converted.mainResults,
            normalNBestResults: $0.mainResults,
            hiragana: previewPrefixHiragana
        )
    } ?? converted.mainResults
    let cursorPrefixFirstClauseResults = normalNBestConverted.map {
        mergeZenzaiMainResultsWithNormalNBest(
            zenzaiResults: converted.firstClauseResults,
            normalNBestResults: $0.firstClauseResults,
            hiragana: previewPrefixHiragana,
            filterZenzaiAlternatives: false
        )
    } ?? converted.firstClauseResults
    if let normalNBestConverted {
        serverLog(
            "DEBUG",
            "GetComposedTextForCursorPrefix: merged Zenzai candidates firstClauseCandidateCount=\(cursorPrefixFirstClauseResults.count) mainCandidateCount=\(cursorPrefixMainResults.count) zenzaiFirstClauseCandidateCount=\(converted.firstClauseResults.count) zenzaiMainCandidateCount=\(converted.mainResults.count) normalNBestFirstClauseCandidateCount=\(normalNBestConverted.firstClauseResults.count) normalNBestMainCandidateCount=\(normalNBestConverted.mainResults.count) suffix_len=\(suffixAfterCursor.count);\(diagnosticDetails())"
        )
    }
    var cursorPrefixResolutionCache: [String: CandidateDisplayResolution] = [:]
    let boundaryFirstClauseResults = cursorPrefixBoundaryFirstClauseResults(
        zenzaiFirstClauseResults: converted.firstClauseResults,
        mergedFirstClauseResults: cursorPrefixFirstClauseResults
    )
    let firstClauseCorrespondingCount = requiredBoundary
        ?? cursorPrefixFirstClauseCorrespondingCount(
            firstClauseResults: boundaryFirstClauseResults,
            originalComposingText: prefixComposingText,
            previewComposingText: previewPrefixComposingText,
            resolutionCache: &cursorPrefixResolutionCache
        )
    let preliminaryCursorPrefixResults = cursorPrefixCandidateDisplayResults(
        mainResults: cursorPrefixMainResults,
        firstClauseResults: cursorPrefixFirstClauseResults,
        firstClauseCorrespondingCount: firstClauseCorrespondingCount,
        originalComposingText: prefixComposingText,
        previewComposingText: previewPrefixComposingText,
        previewHiragana: previewPrefixHiragana,
        resolutionCache: &cursorPrefixResolutionCache
    )
    let shouldRequestExactClauseResults = preliminaryCursorPrefixResults.count < serverState.cursorPrefixExactClauseSupplementCandidateThreshold
    var exactClauseResults: [Candidate] = []
    if let firstClauseCorrespondingCount, shouldRequestExactClauseResults {
        let exactClauseComposingText = makeCursorPrefixExactClauseComposingText(
            prefixComposingText: prefixComposingText,
            correspondingCount: firstClauseCorrespondingCount
        )
        let exactClausePreviewState = makeCandidatePreviewComposingText(
            from: exactClauseComposingText
        )
        let useZenzaiForExactClause = effectiveZenzaiEnabledForCandidates(
            isConfigured: runtimeZenzaiEnabled,
            inputCount: exactClauseComposingText.input.count,
            hiraganaCount: exactClauseComposingText.convertTarget.count
        )
        if useZenzaiForExactClause == useZenzai
            && exactClausePreviewState.composingText == previewPrefixComposingText
        {
            hotPathDiagnostics.skippedRedundantExactClauseCount += 1
        } else {
            if useZenzai && !useZenzaiForExactClause {
                hotPathDiagnostics.nonZenzaiExactClauseFallbackCount += 1
            }
            let exactClauseOptions = useZenzaiForExactClause == useZenzai
                ? options
                : getOptions(
                    context: contextString,
                    zenzaiEnabled: useZenzaiForExactClause,
                    requestRichCandidates: serverRuntimeRequestRichCandidates
                )
            var cachedExactClauseDiagnosticDetails: String?
            func exactClauseDiagnosticDetails() -> String {
                if let cachedExactClauseDiagnosticDetails {
                    return cachedExactClauseDiagnosticDetails
                }
                let built = zenzaiDiagnosticDetails(
                    snapshot: zenzaiDiagnosticSnapshot(),
                    contextLength: contextString.count,
                    inputCount: exactClauseComposingText.input.count,
                    hiraganaLength: exactClauseComposingText.convertTarget.count,
                    previewHiraganaLength: exactClausePreviewState.composingText.convertTarget.count,
                    useZenzai: useZenzaiForExactClause,
                    syntheticEndOfText: exactClausePreviewState.syntheticEndOfText
                )
                cachedExactClauseDiagnosticDetails = built
                return built
            }
            serverLog(
                "DEBUG",
                "GetComposedTextForCursorPrefix: requestCandidates exactClause begin correspondingCount=\(firstClauseCorrespondingCount) \(exactClauseDiagnosticDetails())"
            )
            let exactClauseRequestStart = performanceEnabled ? performanceNow() : 0
            let exactClauseHybrid = requestCandidatesWithOptionalNormalNBestSupplement(
                inputData: exactClausePreviewState.composingText,
                options: exactClauseOptions,
                useZenzai: useZenzaiForExactClause
            )
            let exactClauseConverted = exactClauseHybrid.primary
            let exactClauseNormalNBestConverted = exactClauseHybrid.normalNBestSupplement
            exactClauseResults = exactClauseNormalNBestConverted.map {
                mergeZenzaiMainResultsWithNormalNBest(
                    zenzaiResults: exactClauseConverted.mainResults,
                    normalNBestResults: $0.mainResults,
                    hiragana: exactClausePreviewState.composingText.convertTarget
                )
            } ?? exactClauseConverted.mainResults
            if let exactClauseNormalNBestConverted {
                serverLog(
                    "DEBUG",
                    "GetComposedTextForCursorPrefix: merged exactClause Zenzai candidates candidateCount=\(exactClauseResults.count) zenzaiCandidateCount=\(exactClauseConverted.mainResults.count) normalNBestCandidateCount=\(exactClauseNormalNBestConverted.mainResults.count) correspondingCount=\(firstClauseCorrespondingCount) \(exactClauseDiagnosticDetails())"
                )
            }
            if performanceEnabled {
                let exactClauseRequestMs = elapsedPerformanceMilliseconds(since: exactClauseRequestStart)
                performanceLog(
                    operation: "get_composed_text_for_cursor_prefix",
                    stage: "request_candidates_exact_clause",
                    elapsedMs: exactClauseRequestMs,
                    details: "candidate_count=\(exactClauseResults.count);zenzai_candidate_count=\(exactClauseConverted.mainResults.count);normal_nbest_candidate_count=\(exactClauseNormalNBestConverted?.mainResults.count ?? 0);hybrid_supplement=\(exactClauseNormalNBestConverted != nil);corresponding_count=\(firstClauseCorrespondingCount);\(exactClauseDiagnosticDetails())"
                )
            }
            serverLog(
                "DEBUG",
                "GetComposedTextForCursorPrefix: requestCandidates exactClause returned candidateCount=\(exactClauseResults.count) zenzaiCandidateCount=\(exactClauseConverted.mainResults.count) normalNBestCandidateCount=\(exactClauseNormalNBestConverted?.mainResults.count ?? 0) correspondingCount=\(firstClauseCorrespondingCount) \(exactClauseDiagnosticDetails())"
            )
        }
    }
    let rawCursorPrefixResults = exactClauseResults.isEmpty
        ? preliminaryCursorPrefixResults
        : cursorPrefixCandidateDisplayResults(
            mainResults: cursorPrefixMainResults,
            firstClauseResults: cursorPrefixFirstClauseResults,
            exactClauseResults: exactClauseResults,
            firstClauseCorrespondingCount: firstClauseCorrespondingCount,
            originalComposingText: prefixComposingText,
            previewComposingText: previewPrefixComposingText,
            previewHiragana: previewPrefixHiragana,
            resolutionCache: &cursorPrefixResolutionCache
        )
    let cursorPrefixResults = prioritizeAutomaticKeyboardTypoCandidates(
        prioritizeLearningSelectionOverrides(rawCursorPrefixResults, ruby: previewPrefixHiragana) { $0.candidate },
        hiragana: previewPrefixHiragana + suffixAfterCursor
    ) { $0.candidate }
    if performanceEnabled {
        let totalMs = elapsedPerformanceMilliseconds(since: totalStart)
        performanceLog(
            operation: "get_composed_text_for_cursor_prefix",
            stage: "total_before_ffi_candidates",
            elapsedMs: totalMs,
            details: "candidate_count=\(cursorPrefixResults.count);first_clause_candidate_count=\(cursorPrefixFirstClauseResults.count);main_candidate_count=\(cursorPrefixMainResults.count);zenzai_first_clause_candidate_count=\(converted.firstClauseResults.count);zenzai_main_candidate_count=\(converted.mainResults.count);normal_nbest_first_clause_candidate_count=\(normalNBestConverted?.firstClauseResults.count ?? 0);normal_nbest_main_candidate_count=\(normalNBestConverted?.mainResults.count ?? 0);exact_clause_candidate_count=\(exactClauseResults.count);suffix_len=\(suffixAfterCursor.count);\(diagnosticDetails())"
        )
    }
    let buildStart = performanceEnabled ? performanceNow() : 0
    var resolveCandidateCompositionMs = 0
    var strdupCandidatesMs = 0
    var result: [FFICandidate] = []
    result.reserveCapacity(cursorPrefixResults.count)
    let learningCandidateBatchFirstId = cacheLearningCandidates(
        cursorPrefixResults.map(\.candidate)
    )
    let ffiHiragana = previewPrefixHiragana + suffixAfterCursor

    for i in 0..<cursorPrefixResults.count {
        let cursorPrefixResult = cursorPrefixResults[i]
        let candidate = cursorPrefixResult.candidate

        let resolveStart = performanceEnabled ? performanceNow() : 0
        let resolvedCandidate = resolveCandidateCompositionForDisplay(
            originalComposingText: prefixComposingText,
            previewComposingText: previewPrefixComposingText,
            candidateComposingCount: candidate.composingCount,
            resolutionCache: &cursorPrefixResolutionCache
        )
        if performanceEnabled {
            resolveCandidateCompositionMs += elapsedPerformanceMilliseconds(since: resolveStart)
        }
        let correspondingCount = resolvedCandidate.correspondingCount

        let strdupStart = performanceEnabled ? performanceNow() : 0
        let text = _strdup(cursorPrefixResult.displayText)
        let subtext = _strdup(resolvedCandidate.remainingConvertTarget + suffixAfterCursor)
        let hiragana = i == 0 ? _strdup(ffiHiragana) : nil
        if performanceEnabled {
            strdupCandidatesMs += elapsedPerformanceMilliseconds(since: strdupStart)
        }

        result.append(
            FFICandidate(
                text: text,
                subtext: subtext,
                hiragana: hiragana,
                correspondingCount: Int32(correspondingCount),
                candidateId: learningCandidateId(at: i, batchFirstId: learningCandidateBatchFirstId)
            )
        )
    }

    lengthPtr.pointee = CInt(result.count)
    let listPointer = to_list_pointer(result)
    if performanceEnabled {
        let stringAllocationCount = result.isEmpty ? 0 : result.count * 2 + 1
        performanceLog(
            operation: "get_composed_text_for_cursor_prefix",
            stage: "resolve_candidate_composition",
            elapsedMs: resolveCandidateCompositionMs,
            details: "candidate_count=\(result.count);cache_entries=\(cursorPrefixResolutionCache.count);suffix_len=\(suffixAfterCursor.count);\(diagnosticDetails())"
        )
        performanceLog(
            operation: "get_composed_text_for_cursor_prefix",
            stage: "strdup_candidates",
            elapsedMs: strdupCandidatesMs,
            details: "candidate_count=\(result.count);string_allocations=\(stringAllocationCount);suffix_len=\(suffixAfterCursor.count);\(diagnosticDetails())"
        )
        performanceLog(
            operation: "get_composed_text_for_cursor_prefix",
            stage: "build_ffi_candidates_total",
            elapsedMs: elapsedPerformanceMilliseconds(since: buildStart),
            details: "candidate_count=\(result.count);first_clause_candidate_count=\(cursorPrefixFirstClauseResults.count);main_candidate_count=\(cursorPrefixMainResults.count);zenzai_first_clause_candidate_count=\(converted.firstClauseResults.count);zenzai_main_candidate_count=\(converted.mainResults.count);normal_nbest_first_clause_candidate_count=\(normalNBestConverted?.firstClauseResults.count ?? 0);normal_nbest_main_candidate_count=\(normalNBestConverted?.mainResults.count ?? 0);exact_clause_candidate_count=\(exactClauseResults.count);cache_entries=\(cursorPrefixResolutionCache.count);string_allocations=\(stringAllocationCount);learning_cache_batches=\(serverState.learningCandidateCache.batchCount);learning_cache_slots=\(serverState.learningCandidateCache.slotCount);learning_cache_protected_slots=\(serverState.learningCandidateCache.protectedSlotCount);suffix_len=\(suffixAfterCursor.count);\(diagnosticDetails())"
        )
    }
    candidateCrashTrace(
        useZenzai: useZenzai,
        operation: "GetComposedTextForCursorPrefix",
        stage: "requestCandidates",
        state: "completed",
        details: "candidate_count=\(result.count);first_clause_candidate_count=\(cursorPrefixFirstClauseResults.count);main_candidate_count=\(cursorPrefixMainResults.count);zenzai_first_clause_candidate_count=\(converted.firstClauseResults.count);zenzai_main_candidate_count=\(converted.mainResults.count);normal_nbest_first_clause_candidate_count=\(normalNBestConverted?.firstClauseResults.count ?? 0);normal_nbest_main_candidate_count=\(normalNBestConverted?.mainResults.count ?? 0);exact_clause_candidate_count=\(exactClauseResults.count);suffix_len=\(suffixAfterCursor.count);\(diagnosticDetails())"
    )
    serverLog("DEBUG", "GetComposedTextForCursorPrefix: postprocessCandidates completed candidateCount=\(result.count) firstClauseCandidateCount=\(cursorPrefixFirstClauseResults.count) mainCandidateCount=\(cursorPrefixMainResults.count) zenzaiFirstClauseCandidateCount=\(converted.firstClauseResults.count) zenzaiMainCandidateCount=\(converted.mainResults.count) normalNBestFirstClauseCandidateCount=\(normalNBestConverted?.firstClauseResults.count ?? 0) normalNBestMainCandidateCount=\(normalNBestConverted?.mainResults.count ?? 0) exactClauseCandidateCount=\(exactClauseResults.count) suffix_len=\(suffixAfterCursor.count);\(diagnosticDetails())")
    serverLog("DEBUG", "GetComposedTextForCursorPrefix: completed candidateCount=\(result.count) suffix_len=\(suffixAfterCursor.count);\(diagnosticDetails())")

    return listPointer
}
