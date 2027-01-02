# Conversion evaluation fixture

`conversion-evaluation.json` is a fixed, manually authored, exploratory corpus
for evaluating Japanese conversion models (such as Zenz models in
`ZenzModelEvaluationTests.swift`). It is intentionally small and must not be
represented as a general Japanese conversion benchmark.

Each case has stable fields:

| Field | Meaning |
| --- | --- |
| `id` | Stable machine-readable case identifier. Do not renumber or reuse it. |
| `category` | `contextual_homophone`, `common_sentence`, `external_context`, or `public_proper_name`. |
| `reading` | Complete hiragana reading supplied to KKC. |
| `external_context` | Optional left context supplied to the converter as a distinct field. It is not part of `reading`. |
| `acceptable_outputs` | One or more exact full-conversion surfaces counted as correct. |

This fixture is fixed before collecting output. Do not alter a case or append
an acceptable surface after seeing an evaluation result; make a separately
versioned corpus revision when a correction is necessary.

Exact matching deliberately uses an allow-list because ordinary Japanese
orthography has legitimate variants, such as `良い` / `よい` and `行う` /
`行なう`. Add a variant only when it is equally acceptable for the case; do
not use normalization or a fuzzy metric that could make a different word look
correct.

The 40 cases are authored examples, not sampled user text. They cover common
sentences and deliberately disambiguated homophones, but cannot estimate
production accuracy, domain coverage, long-text behavior, or personalization
effects. The four proper-name cases use only well-known public place names;
there are no person, organization, product, or private names. Report that
category separately and do not generalize its result to proper-name conversion.

The fixture contains no secrets or user-originated text.
