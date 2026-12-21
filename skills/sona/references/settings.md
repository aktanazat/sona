# Sona's settings

```bash
sona work settings                                  # dictation, sounds, microphones, cleanup, modes, prompts, vocabulary, writing samples, shortcuts, trackers, prep, your photo, data and log folders
sona work setting theme dark --dry-run
sona work setting push-to-talk false
sona work setting hud-pill-position top             # the pill between dictations moves at once
sona work setting evening-digest-time 19:30
sona work setting cleanup-model gpt-5-mini --provider openai
sona work setting mode <MODE_ID>                    # the capture mode chip
sona work setting dictation-prompt <PROMPT_ID>      # use a prompt
sona work setting keyword-trackers '[{"name":"Pricing","patterns":["price","discount"]}]'
sona work setting-reset shortcut <SHORTCUT_ID>
sona work setting-reset replacements                # back to the starter library
sona work profile-photo --file ~/Pictures/me.jpg    # your own photo, cropped square; or --remove
sona work mode-save --mode-json '<MODE_JSON>'      # one entry of settings --json modes.modes
sona work mode-delete <MODE_ID>
sona work mode-rule-remove <MODE_ID> --app com.apple.mail   # or --website example.com [--match subdomains]
sona work mode-reorder <MODE_ID> <MODE_ID> ...
sona work prompt-save "Short replies" --prompt "Keep it to two lines." [--id <PROMPT_ID>]
sona work prompt-delete <PROMPT_ID>
sona work vocabulary [--mode <MODE_ID>]             # words, snippets, rewrites, emoji, and their switches
sona work vocabulary-add "sona" "Sona" [--mode <MODE_ID>]
sona work vocabulary-remove "sona" [--mode <MODE_ID>]
sona work vocabulary-csv words.csv [--mode <MODE_ID>]
sona work heard-words                               # words meetings keep using that the vocabulary lacks
sona work meeting-words                             # names and words dictation knows from meetings
sona work snippet-save "my address" --text "1 Harbor Way" [--id <SNIPPET_ID>] [--off]
sona work snippet-enable <SNIPPET_ID> [--off]
sona work snippet-delete <SNIPPET_ID>
sona work rewrite-save "dot com" ".com" [--off]     # a phrase that has one takes the new text
sona work rewrite-enable "dot com" [--off]
sona work rewrite-delete "dot com"
sona work emoji-save "party popper" "🎉"
sona work emoji-delete "party popper"
sona work persona-sample-save "A paragraph I wrote." [--id <SAMPLE_ID>]   # five at most
sona work persona-sample-delete <SAMPLE_ID>
sona work workflows [--runs] [--workflow <ID>]      # --trend: runs per day, last 7 days
sona work workflow-enable <WORKFLOW_ID> [--off]
sona work saved-prompts
sona work saved-prompt-runs --meeting <MEETING_ID>  # or --person NAME, --series <MEETING_ID>; their past answers
sona work saved-prompt-save "Risks" --body "What could go wrong?" --about meeting [--schema '<JSON_SCHEMA>'] [--id <PROMPT_ID>]
sona work saved-prompt-delete <PROMPT_ID>
sona work series <MEETING_ID>                       # its series' template and digest choice
sona work series-template <MEETING_ID> one-on-one    # or none, or --custom <TEMPLATE_ID>
sona work series-digest <MEETING_ID> [--off]
sona work evening                                   # today's lines and recordings waiting to be filed
sona work filing <SUGGESTION_ID> [--decline]        # a meeting maybe also takes --title, --person (repeat), --no-people, --no-place
sona work connections                               # connections, send rules, recent sends; no tokens
sona work sync [--meeting <MEETING_ID>]             # cloud sync status, each meeting's sync state, shares; no keys
```

`sona work setting --help` lists every key and the values it takes. Each
write takes `--dry-run`, `--agent`, `--operation-id` and `--json`, needs
outside changes allowed, and obeys the Apply or Suggest setting. The answer
shows the value before and after; asking for the value a setting already has
writes nothing and answers `unchanged:true`. A running Sona reads the settings file again
within a second and follows the change as it does one made in Settings: the
theme, window material, overlay, the pill between dictations, shortcuts, modes,
tray language, log level and quiet speech change at once. A change made in
Sona's window in that same second wins.
Leaving out `--operation-id` makes each call a new change; pass one to make a
retry safe.

The saved prompts, series, workflow and filing writes change the meeting
library, and a running Sona's windows show them within a second. A meeting
kept on this Mac answers not_found; the evening card
leaves out lines drawn on one (`lines_left_out`), its recordings, and
suggestions from a plan heard in one; the connections leave out its sends,
and leave out a send rule for a series kept on this Mac (`rules_left_out`).

Not here, by design: API keys, consent and privacy switches, the meeting prep
switches that read mail or the web, and anything that grants a permission.
Choosing a microphone, offline cleanup, downloading or switching models,
checking for updates, sync, running a saved prompt, writing the evening lines
now, testing or undoing a connection, and the agent panel need the running
app or its keychain, so they stay in its window.
