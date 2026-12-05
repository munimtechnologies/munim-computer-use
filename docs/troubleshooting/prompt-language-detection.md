# Prompt incorrectly identified as Italian

## Cause and fix

The original parsed prompt contains only `Computer Use`, a lock icon, `Cancel`,
and `Continue`. The heading, origin, reason, fields, and explanatory note arrive
later through `cu-prompt-init`. Chrome can capture the sparse shell before that
reply, classify it as Italian, and retain the result after the English content
appears. A fast reply can instead produce an English classification.

The fix renders a useful English loading sentence in the initial HTML and reveals
the completed request after its content and handlers are ready. Both credentials
and site approvals use this page. Translation remains enabled; `lang="en"` alone
did not prevent the original Italian classification.

## Verified on 2026-12-04

- Installed Google Chrome: `158.0.8127.108`.
- Chromium used for extension Translate diagnostics: `159.0.8154.6`.
- Model: the installed Chrome language model, optimization target `2`,
  `TFLite_v1`, model-store version `1679317318`, size `392048` bytes.
- Model SHA-256:
  `a0956386dc64fd9f4883c8741f950cd60a56859616b159c9e4251c9eb0ac5534`.

In a disposable profile with that model loaded, `chrome://translate-internals/`
captured the original shell and reported Italian, score `0.73`, reliable `true`,
adopted language Italian, and translation UI shown. This repeated three times.
The fixed loading text produced reliable English, score `1.00`, on three repeats
with no translation UI. Immediate credential replies produced completed English
content, score `1.00`. The fixed credential dialog also remained English without
an optional agent reason.

The `LanguageDetector` API confirmed the original shell as Italian with confidence
`0.733382523059845` in both installed Chrome and Chromium. Fixed states scored:
loading `0.9997400641441345`, credentials `0.9966082572937012`, and site approval
`0.9992133975028992`, all English. The model-backed regression fails on the original
HTML and passes on the fix.

## Reproduce

Use an isolated browser profile; the regression runner creates one automatically.
Supply the downloaded language model from Chrome's
`optimization_guide_model_store/2/…/model.tflite`:

```sh
node scripts/snapshot-dom.test.mjs --chrome <chrome-binary> --suite prompt --language-model <model.tflite>
```

Add `--prompt-source <baseline-chrome-extension-directory>` to compare an older
prompt. The ordinary suite also checks the loading state and prompt lifecycle
without requiring a downloaded model.

For Translate diagnostics, open `chrome://translate-internals/` before opening
the fixture popup. Warm the renderer, then reload: a new renderer can initially
report model score `0.00`, fall back to declared English, and hide the defect.
`chrome.i18n.detectLanguage` uses a different classifier and returned unreliable
Romanian for the original shell; it is not a substitute for the Translate model.

Relevant Chromium code:
[capture timing](https://github.com/chromium/chromium/blob/main/chrome/renderer/chrome_render_frame_observer.cc),
[Translate model](https://github.com/chromium/chromium/blob/main/components/translate/core/language_detection/language_detection_model.cc),
[shared model](https://github.com/chromium/chromium/blob/main/components/language_detection/core/language_detection_model.cc),
and [model override format](https://github.com/chromium/chromium/blob/main/components/optimization_guide/core/delivery/prediction_model_override.cc).
