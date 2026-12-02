import AudioToolbox
import SwiftUI
import UIKit

@MainActor
private final class KeyboardState: ObservableObject {
    @Published var draft: KeyboardDraft?
    @Published var notice: String?
    @Published var hasFullAccess = false
    private var lastWarm = false
    var session = KeyboardSessionState() {
        willSet {
            let nextWarm = newValue.isWarm(at: Date())
            if nextWarm != lastWarm || newValue.phase != session.phase || newValue.requestID != session.requestID
                || newValue.message != session.message || newValue.heard != session.heard {
                objectWillChange.send()
            }
            lastWarm = nextWarm
        }
    }
    @Published var startURL = DictationLink.url
    @Published var waiting = false
    /// The keyboard's own dictation, which needs the switch and permissions set in the app.
    @Published var dictation = KeyboardDictation.Phase.idle
    @Published var heard: String?
    @Published var needsSetup = true
    /// Where Dictate goes; after the keyboard could not listen, through the app for a while.
    @Published var route = KeyboardRoute.Choice.keyboard
    /// The message on show at the last key press. Any other message is new, and the word
    /// strip gives way to it until the next key.
    @Published var seenMessage: String?
    var warm: Bool { session.isWarm(at: Date()) }
    var hasWarmLease: Bool { lastWarm }
    var newMessage: String? {
        guard hasFullAccess, let message = session.message ?? notice, message != seenMessage else { return nil }
        return message
    }
    var dictating: Bool {
        dictation != .idle || (warm && (session.phase == .listening || session.phase == .finishing))
    }
}

@MainActor
final class KeyboardViewController: UIInputViewController {
    private static let languageKey = "sona.keyboard.language"
    private let state = KeyboardState()
    private let waveform = KeyboardWaveformLevels()
    private let typing = TypingModel()
    private let tools = KeyboardTools()
    private var corrector: TypingCorrector?
    private var emojiCatalog: EmojiCatalog?
    private var session = TypingSession(corrector: nil)
    /// How many times Reset in the app had run when the learning was read, so a reset made
    /// while the keyboard was open is not undone by saving what it had before.
    private var learningResets = 0
    private var minimumHeight: NSLayoutConstraint?
    private var signal: KeyboardSignal?
    private var ticker: Task<Void, Never>?
    private var dictation = KeyboardDictation()
    private var microphone: KeyboardMicrophone?
    private var echo = FieldEcho()
    /// True from the keyboard's own edit until the main loop next turns.
    private var ownEditInFlight = false
    private var editedField: UUID?
    private var lastReloadedDocumentID: UUID?
    private var readingStore = false
    private var needsStoreRead = false
    /// Counts the keyboard showing and hiding, which may bring it to another field.
    private var shownCount = 0
    private let haptic = UIImpactFeedbackGenerator(style: .light)
    private var feel = KeyboardFeelPreferences(defaults: .standard)
    /// Suggestions wait for the run loop after a key, so the key's text goes out first.
    private var suggesting: Task<Void, Never>?
    /// The strip's spelling guesses, worked out once typing pauses.
    private var guessing: Task<Void, Never>?
    private var lastKeyAt = Date.distantPast
    #if DEBUG
    private let frames = FrameMeter()
    private let appearFrames = FrameMeter()
    private let panelFrames = FrameMeter()
    #endif
    private var visible = false
    private var requestedAt: Date?
    private var requestedID: UUID?
    private var warmStyleRequestID: UUID?
    /// The top bar, then the letter layout's rows at the system keyboard's row height. The
    /// iPad's rows are taller, and taller still with the iPad on its side.
    private var wantedHeight: CGFloat {
        let row: CGFloat = if typing.wide {
            view.window.map { $0.bounds.width > $0.bounds.height } == true ? 86 : 66
        } else {
            traitCollection.verticalSizeClass == .compact ? 40 : 54
        }
        return KeyboardView.barHeight + CGFloat(typing.rowCount) * row + 4
    }

    override func viewDidLoad() {
        super.viewDidLoad()
        signal = KeyboardSignal(.state) { [weak self] in
            Task { @MainActor in self?.reload() }
        }
        loadFeel()
        setLanguage(storedLanguage(in: KeyboardLanguages.shared().enabled))
        typing.press = { [weak self] key in self?.press(key) }
        typing.choose = { [weak self] word in self?.choose(word) }
        typing.swipe = { [weak self] path, grid in self?.swipe(path, on: grid) }
        typing.moveCursor = { [weak self] offset in self?.moveCursor(by: offset) ?? 0 }
        typing.deleteWord = { [weak self] in self?.deleteWord() }
        typing.restore = { [weak self] text in self?.restore(text) }
        typing.touched = { [weak self] key in self?.feedback(for: key) }
        requestSupplementaryLexicon { [weak self] lexicon in
            let entries = lexicon.entries.map { (shortcut: $0.userInput, text: $0.documentText) }
            Task { @MainActor in
                entries.forEach { self?.session.lexicon.add(shortcut: $0.shortcut, text: $0.text) }
            }
        }
        tools.field = { [weak self] in
            guard let self else { return nil }
            let (before, after) = textContext
            return FieldText(hostBefore: before, hostAfter: after, selection: textDocumentProxy.selectedText, echo: echo)
        }
        tools.apply = { [weak self] step in self?.applyTool(step) }
        tools.fieldMark = { [weak self] in
            guard let self else { return KeyboardDictation.FieldMark(shown: -1, before: "", traits: "") }
            let proxy = textDocumentProxy
            let context = textContext
            return KeyboardDictation.FieldMark(
                id: documentID, shown: shownCount, before: echo.joining(before: context.before, after: context.after),
                traits: "\(proxy.keyboardType?.rawValue ?? -1) \(proxy.returnKeyType?.rawValue ?? -1)"
            )
        }
        tools.canCopy = { [weak self] in self?.hasFullAccess ?? false }
        tools.snippetsChanged = { [weak self] in self?.applySnippets() }
        tools.recordingStyleChosen = { [weak self] style in self?.chooseWarmStyle(style) }
        #if DEBUG
        tools.toggled = { [weak self] in
            guard let self else { return }
            panelFrames.begin(label: "tools panel")
            Task { [panelFrames] in
                try? await Task.sleep(for: .milliseconds(600))
                panelFrames.end()
            }
        }
        #endif
        let content = KeyboardView(
            state: state,
            typing: typing,
            prepare: { [weak self] in self?.prepareMicrophone() },
            tools: tools,
            waveform: waveform,
            microphone: { [weak self] in self?.start() },
            stop: { [weak self] in self?.finish() },
            insert: { [weak self] in self?.insertDraft() },
            discard: { [weak self] in self?.discardDraft() }
        )
        let host = UIHostingController(rootView: content)
        /* The system passes a touch through wherever the keyboard draws nothing, so the gaps
         * between keys and the space around a suggestion took no taps. A fill too faint to
         * see covers the whole keyboard. */
        host.view.backgroundColor = UIColor(white: 0, alpha: 0.01)
        addChild(host)
        host.view.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(host.view)
        let minimum = view.heightAnchor.constraint(greaterThanOrEqualToConstant: wantedHeight)
        minimumHeight = minimum
        NSLayoutConstraint.activate([
            host.view.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            host.view.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            host.view.topAnchor.constraint(equalTo: view.topAnchor),
            host.view.bottomAnchor.constraint(equalTo: view.bottomAnchor), minimum,
        ])
        host.didMove(toParent: self)
        registerForTraitChanges([UITraitHorizontalSizeClass.self, UITraitVerticalSizeClass.self]) {
            (self: Self, _: UITraitCollection) in self.view.setNeedsLayout()
        }
    }

    override func viewWillLayoutSubviews() {
        super.viewWillLayoutSubviews()
        let wide = traitCollection.horizontalSizeClass == .regular && traitCollection.verticalSizeClass == .regular
        if typing.wide != wide { typing.wide = wide }
        if let minimumHeight, minimumHeight.constant != wantedHeight { minimumHeight.constant = wantedHeight }
    }

    override func viewWillAppear(_ animated: Bool) {
        shownCount += 1
        tools.syncReviews()
        super.viewWillAppear(animated)
        echo.forget()
        let languages = KeyboardLanguages.shared().enabled
        typing.showsLanguageKey = languages.count > 1
        let oldLayout = typing.englishLayout
        loadFeel()
        if !languages.contains(typing.language) {
            setLanguage(languages[0])
        } else if typing.language == .english, oldLayout != typing.englishLayout {
            setLanguage(.english)
        }
        tools.languages = languages
        haptic.prepare()
        if hasFullAccess {
            loadVocabulary()
            loadLearning()
        }
        session.hostChanged(field: documentID, text: fieldText)
        refreshTyping(startingField: true)
        view.setNeedsLayout()
    }

    private func loadFeel() {
        feel = hasFullAccess ? KeyboardFeelPreferences.shared() : KeyboardFeelPreferences(defaults: .standard)
        typing.numberRow = feel.numberRow
        typing.englishLayout = feel.englishLayout
    }

    override func viewWillDisappear(_ animated: Bool) {
        super.viewWillDisappear(animated)
        guard hasFullAccess else { return }
        do {
            if try !KeyboardLearningStore.shared().save(session.learning, readAt: learningResets) {
                session.replaceLearning(KeyboardLearning())
            }
        } catch { state.notice = error.localizedDescription }
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        visible = true
        reload()
        #if DEBUG
        appearFrames.begin(label: "keyboard appearing")
        Task { [appearFrames] in
            try? await Task.sleep(for: .seconds(2))
            appearFrames.end()
        }
        #endif
        /* Setting up the page holds the main thread for about 100 ms on the simulator, so
         * it waits until the keyboard has drawn, then for a moment no finger is on a key:
         * touch tracking runs the loop outside the default mode, and the load waits. */
        Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(400))
            RunLoop.main.perform(inModes: [.default]) {
                MainActor.assumeIsolated { self?.prepareMicrophone() }
            }
        }
        ticker?.cancel()
        ticker = Task { [weak self] in
            while !Task.isCancelled {
                let delay: Duration = if let self, self.requestedAt != nil || self.state.hasWarmLease
                    || self.state.draft != nil || self.state.route == .appSession {
                    .seconds(1)
                } else {
                    .seconds(KeyboardSessionState.heartbeatLifetime)
                }
                try? await Task.sleep(for: delay)
                guard !Task.isCancelled else { return }
                self?.reload(fallback: true)
            }
        }
    }

    override func viewDidDisappear(_ animated: Bool) {
        super.viewDidDisappear(animated)
        shownCount += 1
        dictate(.hidden)
        tools.keyboardHidden()
        visible = false
        ticker?.cancel()
        ticker = nil
    }

    override func textWillChange(_ textInput: (any UITextInput)?) {
        super.textWillChange(textInput)
        hostChanged()
    }

    override func textDidChange(_ textInput: (any UITextInput)?) {
        super.textDidChange(textInput)
        echo.hostNoticed()
        hostChanged()
        if documentID != lastReloadedDocumentID { reload() }
        refreshTyping(startingField: false)
    }

    override func selectionWillChange(_ textInput: (any UITextInput)?) {
        super.selectionWillChange(textInput)
        hostChanged()
    }

    override func selectionDidChange(_ textInput: (any UITextInput)?) {
        super.selectionDidChange(textInput)
        echo.hostNoticed()
        hostChanged()
    }

    /// A report that arrives while the keyboard's own edit is still going through is that
    /// edit. Text the keyboard did not write, or another field, empties the strip until it
    /// is worked out again for the field as it is now; a cursor move alone does not.
    private func hostChanged() {
        let field = documentID
        let own = ownEditInFlight && field == editedField
        let (before, after) = textContext
        echo.hostReported(before: before, after: after, ownEdit: own)
        guard !own, session.hostChanged(field: field, text: before + after) else { return }
        typing.suggestions = nil
        scheduleSuggestions()
    }

    private typealias TextContext = (before: String, after: String)

    private var textContext: TextContext {
        let proxy = textDocumentProxy
        return (proxy.documentContextBeforeInput ?? "", proxy.documentContextAfterInput ?? "")
    }

    private var fieldText: String {
        let (before, after) = textContext
        return echo.joining(before: before, after: after) + after
    }

    /// UIKit declares this nonnull, yet some fields hand over nil, and Swift's bridge to a
    /// non-optional UUID traps on it. The same getter, declared optional, keeps nil as nil.
    private var documentID: UUID? {
        unsafeBitCast(textDocumentProxy as AnyObject, to: OptionalDocumentIdentifier.self).documentIdentifier
    }

    /// Correction is off where the field asks for it, and in fields for passwords, numbers,
    /// addresses and links, where a dictionary word is rarely what was meant.
    private var corrects: Bool {
        let proxy = textDocumentProxy
        guard proxy.autocorrectionType != .no, proxy.isSecureTextEntry != true else { return false }
        switch proxy.keyboardType ?? .default {
        case .URL, .emailAddress, .numberPad, .phonePad, .namePhonePad, .decimalPad, .asciiCapableNumberPad: return false
        default: return true
        }
    }

    private func storedLanguage(in enabled: [TypingLanguage]) -> TypingLanguage {
        let stored = UserDefaults.standard.string(forKey: Self.languageKey).flatMap(TypingLanguage.init(rawValue:))
        return stored.flatMap { enabled.contains($0) ? $0 : nil } ?? enabled[0]
    }

    /// Letters, spelling, next words and the language dictation listens in all follow the
    /// typing language. Emoji found by word need English words. The next-word table, the
    /// common words and the emoji come in a moment later, read off the main thread the first
    /// time.
    private func setLanguage(_ language: TypingLanguage) {
        typing.language = language
        let corrector = TypingCorrector(language: language.rawValue, grid: typing.letterGrid)
        self.corrector = corrector
        session = TypingSession(
            corrector: corrector, lexicon: session.lexicon, learning: session.learning,
            emoji: language == .english ? { [weak self] in self?.emojiCatalog?.emoji(for: $0) } : { _ in nil }
        )
        applySnippets()
        session.hostChanged(field: documentID, text: fieldText)
        Task { [weak self] in
            async let table = NextWords.table(for: language)
            async let common = CommonWords.list(for: language)
            async let emoji = language == .english ? EmojiCatalog.shared.value : nil
            let (loadedTable, loadedCommon, loadedEmoji) = await (table, common, emoji)
            corrector?.common = loadedCommon
            guard let self, typing.language == language else { return }
            session.predictor = loadedTable
            if let loadedEmoji { emojiCatalog = loadedEmoji }
            refreshSuggestions()
            /* Apple's checker loads its dictionary on its first call, which would otherwise
             * be the first space: 4 to 23 ms in a fresh keyboard on the simulator. So it is
             * asked once no key has come for a second, when no finger is on a key (touch
             * tracking runs the loop outside the default mode). */
            repeat {
                try? await Task.sleep(for: .milliseconds(250))
            } while Date().timeIntervalSince(lastKeyAt) < 1
            RunLoop.main.perform(inModes: [.default]) { [weak self] in
                MainActor.assumeIsolated {
                    guard let corrector, let self, self.corrector === corrector else { return }
                    corrector.warmUp()
                    self.session.forgetLearnedTypos()
                }
            }
        }
        primaryLanguage = language.rawValue
        tools.typingLanguage = language.rawValue
        state.startURL = DictationLink.keyboardURL(documentID: documentID, language: language)
        UserDefaults.standard.set(language.rawValue, forKey: Self.languageKey)
        refreshShift(textContext)
        view.setNeedsLayout()
    }

    private func press(_ key: Key) {
        if tools.type(key, face: typing.face(of:)) {
            if typing.shift == .once { typing.shift = .off }
            return
        }
        typing.hasTyped = true
        if state.notice != nil { state.notice = nil }
        if tools.notice != nil { tools.notice = nil }
        if state.seenMessage != state.session.message { state.seenMessage = state.session.message }
        switch key {
        case let .character(text):
            let character = typing.face(of: text)
            if ".,!?;:)\"".contains(character) {
                endWord(with: character)
            } else {
                apply(session.type(character))
            }
            if character == "'" { typing.layer = .letters }
        case .domain:
            apply(session.type(TypingModel.domains[0]))
        case .space, .newLine:
            endWord(with: key == .space ? " " : "\n")
            typing.layer = .letters
        case .delete:
            let context = textContext
            apply(
                session.backspace(before: knownBefore(context)),
                to: context
            )
        case .shift:
            toggleShift()
            return
        case let .layer(layer):
            typing.layer = layer
            return
        case .language:
            setLanguage(KeyboardLanguages.shared().next(after: typing.language))
        case .nextKeyboard:
            advanceToNextInputMode()
            return
        case .dismissKeyboard:
            dismissKeyboard()
            return
        }
        afterKey()
    }

    private func endWord(with separator: String) {
        let context = textContext
        apply(session.end(
            with: separator, before: knownBefore(context), corrects: mayCorrect(context)
        ), to: context)
    }

    private func afterKey() {
        lastKeyAt = Date()
        scheduleSuggestions()
    }

    private func choose(_ word: String) {
        typing.hasTyped = true
        let context = textContext
        apply(session.choose(word, before: knownBefore(context)), to: context)
        afterKey()
    }

    /// A swipe types the word its path most likely spelled, cased for where it lands; the
    /// strip then offers the runners-up.
    private func swipe(_ path: [CGPoint], on grid: KeyGrid) {
        guard let corrector else { return }
        let decoder = SwipeDecoder(language: typing.language, centres: grid.letterCentres, keyWidth: grid.unit)
        let words = decoder.words(
            for: path, dictionary: corrector.completions(of:), names: session.lexicon.names + session.lexicon.learned
        )
        guard !words.isEmpty else { return }
        if tools.composing != nil { return tools.type(word: words[0]) }
        typing.hasTyped = true
        state.notice = nil
        tools.notice = nil
        state.seenMessage = state.session.message
        let context = textContext
        let before = echo.joining(before: context.before, after: context.after)
        let landing = before + TypingSession.joiningSpace(before: before)
        let capital = typing.shift != .off || capitalizes(before: landing)
        let cased = words.map { word in
            if typing.shift == .locked { return word.uppercased() }
            return capital ? word.prefix(1).uppercased() + word.dropFirst() : word
        }
        apply(session.swipe(cased, before: before), to: context)
        afterKey()
    }

    private func apply(_ edit: TypingSession.Edit, to context: TextContext? = nil) {
        markOwnEdit()
        let (before, after) = context ?? textContext
        echo.edited(before: before, after: after, deleting: edit.deleteCount, inserting: edit.insert)
        textDocumentProxy.apply(edit)
        recordEdit()
    }

    private func recordEdit() {
        let context = textContext
        session.edited(
            field: documentID, text: echo.joining(before: context.before, after: context.after) + context.after
        )
        refreshShift(context)
    }

    /// Host reports from now until the main loop next turns are this edit going through.
    private func markOwnEdit() {
        editedField = documentID
        ownEditInFlight = true
        DispatchQueue.main.async { [weak self] in self?.ownEditInFlight = false }
    }

    /// Moves the cursor by up to `offset` characters, as far as the text the field shares
    /// goes; returns how far it went.
    private func moveCursor(by offset: Int) -> Int {
        guard tools.composing == nil else { return 0 }
        let proxy = textDocumentProxy
        let room = offset < 0 ? -(proxy.documentContextBeforeInput?.count ?? 0) : proxy.documentContextAfterInput?.count ?? 0
        let moved = offset < 0 ? max(offset, room) : min(offset, room)
        guard moved != 0 else { return 0 }
        proxy.adjustTextPosition(byCharacterOffset: moved)
        typing.hasTyped = true
        refreshShift(textContext)
        afterKey()
        return moved
    }

    private func deleteWord() -> String? {
        guard tools.composing == nil else { return nil }
        markOwnEdit()
        guard let taken = textDocumentProxy.takeWord(echo: &echo) else { return nil }
        recordEdit()
        afterKey()
        return taken
    }

    /// Puts back what a slide on delete took; a long selection it took leaves nothing to put back.
    private func restore(_ text: String) {
        guard tools.composing == nil, !text.isEmpty else { return }
        apply(TypingSession.Edit(insert: text))
        afterKey()
    }

    /// The system keyboard's click and tap as a finger lands: a click for letters, another
    /// sound for delete and for keys that change the keyboard. iOS lets a keyboard make
    /// them only with Full Access.
    private func feedback(for key: Key) {
        guard hasFullAccess else { return }
        if feel.haptics {
            haptic.impactOccurred(intensity: 0.6)
            haptic.prepare()
        }
        guard feel.sounds else { return }
        switch key {
        case .character, .domain: AudioServicesPlaySystemSound(1104)
        case .delete: AudioServicesPlaySystemSound(1155)
        default: AudioServicesPlaySystemSound(1156)
        }
    }

    /// A change from the tools, applied as a key's edit is so the field memory sees it. A
    /// move to the end of the field first is the host's own report from then on.
    private func applyTool(_ step: FieldText.Step) {
        if step.move > 0 {
            echo.forget()
            textDocumentProxy.adjustTextPosition(byCharacterOffset: step.move)
        }
        apply(step.edit)
        afterKey()
    }

    /// A word with letters right after the cursor is being edited in the middle, so ending
    /// it here must not rewrite it.
    private func mayCorrect(_ context: TextContext) -> Bool {
        corrects && context.after.first.map(TypingText.isWordCharacter) != true
    }

    /// The text before the cursor as the keyboard's own edits leave it. A host still behind
    /// those edits applies the next one after them, in order, so a word is corrected as
    /// typed rather than as the host last reported it.
    private func knownBefore(_ context: TextContext) -> String {
        echo.joining(before: context.before, after: context.after)
    }

    private func toggleShift() {
        if session.tapShift(at: Date()) {
            typing.shift = .locked
        } else {
            typing.shift = typing.shift == .off ? .once : .off
        }
    }

    private func refreshTyping(startingField: Bool) {
        let proxy = textDocumentProxy
        typing.returnKey = ReturnKey(proxy.returnKeyType ?? .default)
        typing.showsNextKeyboard = needsInputModeSwitchKey
        switch proxy.keyboardType ?? .default {
        case .emailAddress: typing.extraKeys = ["@", "."]
        case .URL: typing.extraKeys = ["/", "."]
        case .webSearch: typing.extraKeys = ["."]
        default: typing.extraKeys = []
        }
        typing.showsDomainKey = [.emailAddress, .URL].contains(proxy.keyboardType ?? .default)
        if startingField {
            switch proxy.keyboardType ?? .default {
            case .numberPad, .phonePad, .decimalPad, .asciiCapableNumberPad, .numbersAndPunctuation:
                typing.layer = .numbers
            default:
                typing.layer = .letters
            }
        }
        refreshShift(textContext)
        scheduleSuggestions()
    }

    /// Runs after every edit, so the memory of the edit is checked against what the host
    /// shows as soon as the keyboard reads it again.
    private func refreshShift(_ context: TextContext) {
        echo.hostReported(before: context.before, after: context.after, ownEdit: true)
        guard typing.shift != .locked else { return }
        typing.shift = capitalizes(before: context.before) ? .once : .off
    }

    /// Whether the field's capitalization asks for a capital after `before`.
    private func capitalizes(before: String) -> Bool {
        return switch textDocumentProxy.autocapitalizationType ?? .sentences {
        case .allCharacters: true
        case .words: before.last.map(\.isWhitespace) ?? true
        case .sentences: TypingText.startsSentence(before: before[...])
        case .none: false
        @unknown default: false
        }
    }

    private func scheduleSuggestions() {
        guard suggesting == nil else { return }
        suggesting = Task { [weak self] in
            await Task.yield()
            self?.suggesting = nil
            self?.refreshSuggestions()
        }
    }

    /// Completions show at once; spelling guesses, which cost milliseconds in Apple's checker
    /// on the main thread, follow when no key has come for 80 ms. Space still corrects at
    /// once, from the same guesses. Next words after a space start with a capital where the
    /// field wants one.
    private func refreshSuggestions() {
        showSuggestions(guessing: false)
        guessing?.cancel()
        guessing = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(80))
            guard !Task.isCancelled else { return }
            self?.showSuggestions(guessing: true)
        }
    }

    private func showSuggestions(guessing: Bool) {
        let context = textContext
        let before = knownBefore(context)
        let ready = mayCorrect(context)
        let offer = ready ? session.suggestions(before: before, guessing: guessing) : nil
        /* A correction on show stays while the same word goes on, with the word as now typed
         * in its quoted slot, until the guesses for the new letter replace it, so the strip
         * does not blink on every key. A change the keyboard did not make, which includes
         * another field, has emptied the strip, so nothing is kept across one. */
        if !guessing, ready, offer?.correction == nil, let shown = typing.suggestions, shown.correction != nil,
           let word = TypingText.word(before: before), word.hasPrefix(shown.typed) {
            typing.suggestions = Suggestions(typed: String(word), correction: shown.correction, others: shown.others)
            return
        }
        guard let found = offer else {
            typing.suggestions = nil
            return
        }
        guard found.typed.isEmpty, typing.shift != .off else {
            typing.suggestions = found
            return
        }
        let cased = found.others.map { typing.shift == .locked ? $0.uppercased() : $0.prefix(1).uppercased() + $0.dropFirst() }
        typing.suggestions = Suggestions(typed: "", correction: nil, others: cased)
    }

    private func loadVocabulary() {
        do {
            let store = try KeyboardVocabularyStore.shared()
            tools.profile = try store.profile()
            try store.load().forEach { session.lexicon.addName($0) }
        } catch { show(error) }
    }

    /// The learning is decoded off the main thread; Reset in the app may have emptied it.
    private func loadLearning() {
        Task { [weak self] in
            let stored = await Task.detached(priority: .userInitiated) { KeyboardLearningStore.shared().load() }.value
            self?.session.replaceLearning(stored.learning)
            self?.learningResets = stored.resets
        }
    }

    /// Keywords he saved in the keyboard expand as he types them.
    private func applySnippets() {
        session.snippets = Dictionary(tools.snippets.map { ($0.trigger.lowercased(), $0.expansion) }) { _, newer in newer }
    }

    /// What the app last left for the keyboard: its dictation session and a draft.
    private typealias Stored = (session: KeyboardSessionState, draft: KeyboardDraftState)

    private nonisolated static func readStored() throws -> Stored {
        (try KeyboardSessionStore.shared().state(), try KeyboardDraftStore.shared().load())
    }

    private func reload(fallback: Bool = false) {
        guard visible else { return }
        guard hasFullAccess else { reload(nil); return }
        if readingStore {
            if !fallback { needsStoreRead = true }
            return
        }
        readingStore = true
        Task {
            defer { readingStore = false }
            repeat {
                needsStoreRead = false
                let shown = shownCount
                let field = documentID
                let result = await Task.detached(priority: .userInitiated) { Result { try Self.readStored() } }.value
                guard visible else { return }
                guard hasFullAccess else { reload(nil); return }
                if shown == shownCount, field == documentID { reload(result) }
                else { needsStoreRead = true }
            } while needsStoreRead
        }
    }

    private func reload(_ stored: Result<Stored, Error>?) {
        guard visible else { return }
        lastReloadedDocumentID = documentID
        if state.hasFullAccess != hasFullAccess { state.hasFullAccess = hasFullAccess }
        let url = DictationLink.keyboardURL(documentID: lastReloadedDocumentID, language: typing.language)
        if state.startURL != url { state.startURL = url }
        guard hasFullAccess, let stored else {
            if state.draft != nil { state.draft = nil }
            state.session = KeyboardSessionState()
            if state.notice != nil { state.notice = nil }
            if !state.needsSetup { state.needsSetup = true }
            return
        }
        let needsSetup = !DictationPreferences.keyboardEnabled || !DictationPreferences.keyboardMicrophoneAllowed
        if state.needsSetup != needsSetup { state.needsSetup = needsSetup }
        do {
            let (session, draft) = try stored.get()
            state.session = session
            if let requestedAt {
                if state.session.requestID == requestedID {
                    self.requestedAt = nil
                    self.requestedID = nil
                    state.waiting = false
                } else if Date().timeIntervalSince(requestedAt) >= 3 {
                    self.requestedAt = nil
                    self.requestedID = nil
                    state.session.heartbeat = .distantPast
                    state.waiting = false
                    state.notice = NSLocalizedString("keyboard.sessionEnded", comment: "")
                }
            }
            if dictation.phase == .idle, state.warm, state.session.requestID != nil,
               state.session.phase == .listening || state.session.phase == .finishing {
                if state.route != .appSession { state.route = .appSession }
            }
            switch draft {
            case .waiting(let draft):
                if state.draft != draft { state.draft = draft }
                // Never send a delayed result to a different text field or app.
                if let documentID, draft.documentID == documentID { insertDraft(arriving: true) }
            case .expired:
                if state.draft != nil { state.draft = nil }
                let message = KeyboardDraftError.expired.localizedDescription
                if state.notice != message { state.notice = message }
            case .missing:
                if state.draft != nil { state.draft = nil }
            }
            refreshRoute(readingStatus: false)
        } catch { show(error) }
    }

    /// Dictate listens in the keyboard itself; only after the microphone refused it does
    /// Dictate go through the app's warm session, as it did before the keyboard could listen.
    private func start() {
        guard state.route != .keyboard else {
            prepareMicrophone()
            dictate(.start)
            return
        }
        guard hasFullAccess, state.warm else { reload(); return }
        let id = UUID()
        requestedID = id
        requestedAt = Date()
        state.waiting = true
        state.notice = nil
        do {
            try KeyboardSessionStore.shared().send(KeyboardCommand(
                id: UUID(), action: .start, requestID: id,
                documentID: documentID, createdAt: Date(),
                language: tools.recordingLanguage ?? typing.language.rawValue, style: tools.recordingStyle
            ))
            warmStyleRequestID = id
        } catch { state.waiting = false; show(error) }
    }

    private func chooseWarmStyle(_ style: String?) {
        guard hasFullAccess, state.route != .keyboard, let requestID = warmStyleRequestID else { return }
        do {
            try KeyboardSessionStore.shared().chooseStyle(style ?? DictationPreferences.style, for: requestID)
        } catch { show(error) }
    }

    private func finish() {
        guard state.route == .keyboard else { send(.stop); return }
        if dictation.phase != .idle { haptic.impactOccurred(intensity: 0.6) }
        dictate(.stop)
    }

    /// The page loads once the keyboard is on screen and idle, so the first Dictate starts
    /// at once; a Dictate touched before it is ready shows it is listening and starts
    /// capture when the page is.
    private func prepareMicrophone() {
        guard microphone == nil, visible, state.route == .keyboard, !state.needsSetup else { return }
        #if DEBUG
        let began = CACurrentMediaTime()
        defer { appearFrames.mark("page set up, \(Int((CACurrentMediaTime() - began) * 1000)) ms on the main thread, done") }
        #endif
        let microphone = KeyboardMicrophone()
        microphone.onEvent = { [weak self] event in self?.dictate(event) }
        microphone.onNotice = { [weak self] notice in self?.state.notice = notice }
        microphone.onLevel = { [weak self] level in
            guard let self, visible, dictation.phase == .listening else { return }
            waveform.push(level)
        }
        microphone.attach(to: view)
        self.microphone = microphone
    }

    /// A keyboard over its memory limit is ended by the system, so under pressure the page
    /// is let go unless it is listening. The next appear or Dictate sets it up again.
    override func didReceiveMemoryWarning() {
        super.didReceiveMemoryWarning()
        guard let microphone, dictation.phase == .idle else { return }
        microphone.detach()
        self.microphone = nil
    }

    /// Sona's own draft errors say what happened; anything else from the shared storage
    /// is one plain sentence, never the system's wording.
    private func show(_ error: Error) {
        let notice = (error as? KeyboardDraftError)?.localizedDescription
            ?? NSLocalizedString("keyboard.storageFailed", comment: "")
        if state.notice != notice { state.notice = notice }
    }

    /// The recognizer language for the next recording: the one picked for it, else the typing language.
    private var dictationLanguage: String {
        DictationPreferences.recognitionLanguage(for: tools.recordingLanguage ?? typing.language.rawValue)
    }

    /// Where Dictate goes changes only between dictations, so a Finish always reaches the
    /// route that started it, and it reads the app's latest status first.
    private func refreshRoute(readingStatus: Bool) {
        guard !state.dictating, !state.waiting else { return }
        if readingStatus { reload() }
        let choice = KeyboardRoute(defaults: DictationPreferences.shared).choice(at: Date(), warm: state.warm)
        if state.route != choice { state.route = choice }
    }

    private func dictate(_ event: KeyboardDictation.Event) {
        let effects = dictation.handle(event)
        KeyboardRoute(defaults: DictationPreferences.shared).record(effects, at: Date())
        for effect in effects {
            switch effect {
            case .beginCapture:
                waveform.reset()
                state.notice = nil
                haptic.impactOccurred()
                #if DEBUG
                frames.begin()
                #endif
                microphone?.start(language: dictationLanguage, hints: tools.profile.recognitionHints + session.lexicon.names)
            case .endCapture:
                microphone?.end()
            case .abandon:
                microphone?.abandon()
            case let .insert(text):
                insertDictation(text)
            case .fallBack:
                state.notice = state.notice ?? NSLocalizedString("keyboard.micRefused", comment: "")
            }
        }
        #if DEBUG
        if event == .captureStarted { frames.mark("microphone open") }
        if dictation.phase == .idle { frames.end() }
        #endif
        state.dictation = dictation.phase
        state.heard = KeyboardSessionState.heard(dictation.heard)
        refreshRoute(readingStatus: true)
    }

    /// The one step every dictation the keyboard heard goes through: the phone's cleanup and
    /// the Mac profile's replacements, vocabulary and snippets, as dictation in the app
    /// applies them, then the queue Sona keeps in Notes, then the recording's style and
    /// review on the way to the field.
    private func insertDictation(_ heard: String) {
        guard let text = KeyboardDictation.text(of: heard, profile: tools.profile, language: dictationLanguage) else { return }
        do {
            let queue = try KeyboardDictationQueue.shared()
            try queue.enqueue(KeyboardDictationRecord(
                id: UUID(), text: text, date: Date(), language: dictationLanguage, audio: microphone?.takeAudio()
            ))
            Task.detached(priority: .utility) {
                try? queue.trimAudio(maxBytes: 32_000_000, maxAge: 7 * 24 * 60 * 60)
            }
        } catch { show(error) }
        tools.deliver(text, styled: false)
    }

    /// A stop sent before the app has answered the start, as a quick hold-to-talk release
    /// does, withdraws the unread start when the app has not taken it yet; otherwise it names
    /// the request the keyboard just made.
    private func send(_ action: KeyboardCommand.Action) {
        guard hasFullAccess, let id = requestedAt == nil ? state.session.requestID : requestedID else { return }
        do {
            let store = try KeyboardSessionStore.shared()
            if action == .stop, requestedAt != nil, try store.cancelPendingStart(requestID: id) {
                requestedAt = nil
                requestedID = nil
                state.waiting = false
                return
            }
            try store.send(KeyboardCommand(
                id: UUID(), action: action, requestID: id,
                documentID: documentID, createdAt: Date()
            ))
        } catch { show(error) }
    }

    /// A draft that `arriving` from the app goes through the recording's style and review; one
    /// he tapped Insert on goes straight in.
    private func insertDraft(arriving: Bool = false) {
        guard visible, hasFullAccess, let draft = state.draft else { return }
        do {
            let text = try KeyboardDraftStore.shared().take(id: draft.id)
            state.draft = nil
            if arriving {
                tools.deliver(text, styled: true)
            } else {
                let context = textContext
                let before = echo.joining(before: context.before, after: context.after)
                apply(TypingSession.Edit(insert: TypingSession.joiningSpace(before: before) + text), to: context)
                scheduleSuggestions()
            }
        } catch { state.draft = nil; show(error) }
    }

    private func discardDraft() {
        guard hasFullAccess, let draft = state.draft else { return }
        do {
            try KeyboardDraftStore.shared().discard(id: draft.id)
            state.draft = nil
        } catch { show(error) }
    }
}

private struct KeyboardView: View {
    static let barHeight: CGFloat = 46
    /// The whole keyboard, whose top is as high as anything may be drawn.
    private static let space = "keyboard"

    @ObservedObject var state: KeyboardState
    let typing: TypingModel
    let prepare: () -> Void
    let tools: KeyboardTools
    let waveform: KeyboardWaveformLevels
    let microphone: () -> Void
    let stop: () -> Void
    let insert: () -> Void
    let discard: () -> Void

    var body: some View {
        VStack(spacing: 0) {
            bar
                .frame(maxWidth: typing.maxWidth)
                .frame(height: Self.barHeight)
                .padding(.horizontal, 8)
                .zIndex(0)
            GeometryReader { proxy in
                let rowHeight = proxy.size.height / CGFloat(typing.rowCount)
                VStack(spacing: 0) {
                    Spacer(minLength: 0)
                    if state.hasFullAccess, let draft = state.draft {
                        DraftPanel(text: draft.text, insert: insert, discard: discard)
                            .frame(maxWidth: typing.maxWidth)
                            .padding(.horizontal, KeyGrid.margin)
                            .frame(height: rowHeight * CGFloat(typing.rowCount - 1))
                        keys([typing.bottomRow(below: .draft)]).frame(height: rowHeight)
                    } else if tools.isOpen, tools.composing == nil {
                        ToolsPanel(tools: tools, canCopy: state.hasFullAccess)
                            .frame(maxWidth: typing.maxWidth)
                            .frame(height: rowHeight * CGFloat(typing.rowCount - 1))
                            .transition(.opacity.combined(with: .scale(scale: 0.98, anchor: .bottom)))
                        keys([typing.bottomRow(below: .tools)]).frame(height: rowHeight)
                    } else {
                        let rows = typing.rows + [typing.bottomRow(below: .keys)]
                        keys(rows).frame(height: rowHeight * CGFloat(rows.count))
                    }
                }
            }
            .zIndex(1)
        }
        .padding(.bottom, 4)
        .coordinateSpace(.named(Self.space))
        .foregroundStyle(Theme.textPrimary).tint(Theme.accent)
    }

    /// The top bar: the strip or what the keyboard has to say, beside Dictate.
    @ViewBuilder
    private var bar: some View {
        HStack(spacing: 8) {
            ToolsButton(tools: tools)
            if !tools.isOpen, !tools.heldReviews.isEmpty {
                HeldReviewButton(tools: tools)
            }
            if let purpose = tools.composing {
                ComposeBar(tools: tools, purpose: purpose)
            } else {
                status.frame(maxWidth: .infinity, alignment: .leading)
            }
            let ordinaryBar = tools.composing == nil
            if state.hasFullAccess, ordinaryBar || state.dictating || state.waiting {
                if state.waiting {
                    KeyboardWaveform()
                } else if state.dictation == .starting || state.dictation == .listening {
                    KeyboardWaveform(levels: waveform)
                } else if state.route == .appSession, state.warm, state.session.phase == .listening,
                          let request = state.session.requestID {
                    KeyboardWaveform(request: request).id(request)
                }
                control
            } else if ordinaryBar {
                Link("keyboard.openApp", destination: DictationLink.url)
                    .font(.footnote.weight(.semibold))
                    .frame(minHeight: 44)
            }
        }
        .animation(.snappy(duration: 0.24), value: tools.notice)
    }

    private func keys(_ rows: [[KeyCap]]) -> some View {
        KeyRows(model: typing, rows: rows)
            .overlay { SwipeTrail(model: typing) }
            .overlay {
                KeySurface(
                    model: typing, rows: rows,
                    swipes: typing.layer == .letters
                )
            }
            .overlay(alignment: .topLeading) {
                GeometryReader { proxy in
                    let room = proxy.frame(in: .named(Self.space)).minY
                    if let preview = typing.preview {
                        KeyPreviewBalloon(
                            preview: preview, bounds: proxy.size, room: room, spacing: typing.spacing, inPlace: typing.wide
                        )
                    }
                    if let choice = typing.accentChoice {
                        AccentPopup(choice: choice, room: room, rowGap: typing.spacing.rowGap)
                    }
                }
            }
    }

    /// While dictating, the words heard so far; then the word strip while a word is being
    /// typed, unless a message came after the last key; then that message; otherwise nothing.
    @ViewBuilder
    private var status: some View {
        if typing.accentChoice != nil {
            Color.clear
        } else if state.hasFullAccess, state.dictating {
            let heard = state.dictation == .idle ? state.session.heard : state.heard
            Text(verbatim: heard ?? String(localized: "keyboard.listening"))
                .font(.subheadline)
                .foregroundStyle(heard == nil ? Theme.textSecondary : Theme.textPrimary)
                .lineLimit(2)
                .truncationMode(.head)
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentTransition(.opacity)
                .animation(.easeOut(duration: 0.15), value: heard)
                .accessibilityIdentifier("keyboard-heard")
        } else if tools.notice != nil {
            ToolsNotice(tools: tools)
        } else if !tools.isOpen, let suggestions = typing.suggestions, state.newMessage == nil {
            SuggestionStrip(suggestions: suggestions, choose: typing.choose)
        } else if state.hasFullAccess, let notice = state.session.message ?? state.notice {
            Text(notice).font(.caption).foregroundStyle(Theme.textSecondary).lineLimit(2)
                .accessibilityIdentifier("keyboard-status")
        } else if state.hasFullAccess, state.needsSetup {
            Text("keyboard.permission").font(.caption).foregroundStyle(Theme.textSecondary).lineLimit(2)
        } else {
            Color.clear
        }
    }

    /// Before the app has the microphone allowed, Dictate opens it once to ask. After the
    /// keyboard could not listen, Dictate uses the app's warm session, or opens the app.
    /// Once typing starts, a ready Dictate shrinks to its mark so the strip gets the room.
    @ViewBuilder
    private var control: some View {
        Group {
            if state.needsSetup {
                open(DictationLink.keyboardSetupURL)
            } else {
                switch state.route {
                case .keyboard:
                    MicControl(
                        phase: state.dictation == .idle ? .ready : state.dictation == .finishing ? .busy : .listening,
                        prepare: prepare, compact: typing.hasTyped, start: microphone, stop: stop
                    )
                case .appSession:
                    MicControl(
                        phase: state.session.phase == .listening ? .listening
                            : state.session.phase == .finishing || state.waiting ? .busy : .ready,
                        prepare: {}, compact: typing.hasTyped, start: microphone, stop: stop
                    )
                case .openApp:
                    open(state.startURL)
                }
            }
        }
        .animation(.snappy(duration: 0.22), value: typing.hasTyped)
    }

    private func open(_ url: URL) -> some View {
        Link(destination: url) {
            DictateFace(phase: .ready, title: typing.hasTyped ? nil : "dictation.start")
        }
        .accessibilityLabel(Text("dictation.start"))
        .accessibilityIdentifier("keyboard-open-sona")
    }
}

/// The last levels heard, newest last, when the newest came, and how far apart they have
/// been coming, so the bars glide left at the pace the levels arrive instead of stepping
/// or stalling between them.
private struct LevelHistory: Equatable {
    static let count = 32
    private(set) var levels = [Float](repeating: 0, count: count)
    private(set) var at: TimeInterval = 0
    private(set) var pace = Double(KeyboardLevel.interval.components.attoseconds) / 1e18

    /// A loud sound shows at once; a falling one eases off over a few samples.
    func appending(_ level: Float, at time: TimeInterval) -> Self {
        var next = self
        let eased = max(level, (levels.last ?? 0) * 0.6)
        next.levels.removeFirst()
        next.levels.append(min(max(eased, 0), 1))
        if at > 0 {
            next.pace = pace * 0.8 + min(max(time - at, 0.03), 0.25) * 0.2
        }
        next.at = time
        return next
    }
}

@MainActor
@Observable
private final class KeyboardWaveformLevels {
    private(set) var recent = LevelHistory()

    func reset() {
        if recent != LevelHistory() { recent = LevelHistory() }
    }

    func push(_ level: Float) {
        recent = recent.appending(level, at: Date.timeIntervalSinceReferenceDate)
    }
}

/// Mirrored bars that scroll in from the right as Sona hears, fading out to the left and
/// warming toward the newest sound. Before any sound arrives, a soft wave runs along them
/// to show the microphone is opening.
private struct KeyboardWaveform: View {
    private static let pitch: CGFloat = 3.5
    private static let bar: CGFloat = 2.25

    var levels: KeyboardWaveformLevels?
    var request: UUID?
    @State private var appLevels = LevelHistory()
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        let recent = levels?.recent ?? appLevels
        let connecting = recent.at == 0
        TimelineView(.animation(paused: reduceMotion)) { timeline in
            let now = timeline.date.timeIntervalSinceReferenceDate
            Canvas { context, size in
                if connecting {
                    drawConnecting(at: now, in: &context, size: size)
                } else {
                    draw(recent, at: reduceMotion ? recent.at + recent.pace : now, in: &context, size: size)
                }
            }
        }
        .frame(width: 76, height: 30)
        .accessibilityHidden(true)
        .allowsHitTesting(false)
        .task(id: request) {
            guard let request else { return }
            for await sample in KeyboardSessionStore.levelUpdates(for: request) {
                appLevels = appLevels.appending(sample.level, at: Date.timeIntervalSinceReferenceDate)
            }
        }
    }

    private func draw(_ history: LevelHistory, at now: TimeInterval, in context: inout GraphicsContext, size: CGSize) {
        let glide = CGFloat(min(max((now - history.at) / history.pace, 0), 1))
        let count = history.levels.count
        var path = Path()
        for (index, level) in history.levels.enumerated() {
            let x = size.width - Self.bar / 2 - (CGFloat(count - 1 - index) + glide) * Self.pitch
            guard x > -Self.bar else { continue }
            addBar(at: x, height: Self.bar + CGFloat(pow(level, 0.7)) * (size.height - Self.bar), to: &path, size: size)
        }
        fill(path, in: &context, size: size)
    }

    private func drawConnecting(at now: TimeInterval, in context: inout GraphicsContext, size: CGSize) {
        let count = Int(size.width / Self.pitch)
        var path = Path()
        for index in 0..<count {
            let x = size.width - Self.bar / 2 - CGFloat(count - 1 - index) * Self.pitch
            let wave = 0.5 + 0.5 * sin(now * 7 - Double(index) * 0.45)
            addBar(at: x, height: Self.bar + CGFloat(wave * wave) * size.height * 0.3, to: &path, size: size)
        }
        fill(path, in: &context, size: size)
    }

    private func addBar(at x: CGFloat, height: CGFloat, to path: inout Path, size: CGSize) {
        let rect = CGRect(x: x - Self.bar / 2, y: (size.height - height) / 2, width: Self.bar, height: height)
        path.addRoundedRect(in: rect, cornerSize: CGSize(width: Self.bar / 2, height: Self.bar / 2))
    }

    /// Older bars fade out over the left third; the newest take the warmer red.
    private func fill(_ path: Path, in context: inout GraphicsContext, size: CGSize) {
        let gradient = Gradient(stops: [
            .init(color: Theme.recording.opacity(0), location: 0),
            .init(color: Theme.recording.opacity(0.85), location: 0.33),
            .init(color: Theme.recording, location: 0.7),
            .init(color: Theme.recordingWarm, location: 1),
        ])
        context.fill(path, with: .linearGradient(gradient, startPoint: .zero, endPoint: CGPoint(x: size.width, y: 0)))
    }
}

/// Dictate's face: one solid capsule with no ring and no glass, so nothing tints the keys
/// beside it. Ready, it is a key-coloured capsule with the microphone; red is kept for
/// listening, so the bar never looks as if it were recording when it is not.
private struct DictateFace: View {
    let phase: MicControl.Phase
    let title: LocalizedStringKey?
    var pressed = false
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        HStack(spacing: 6) {
            glyph
            if let title {
                Text(title).font(.subheadline.weight(.semibold)).lineLimit(1)
            }
        }
        .foregroundStyle(phase == .ready ? Theme.textPrimary : Color.white)
        .padding(.horizontal, title == nil ? 0 : 14)
        .frame(minWidth: 44, minHeight: 38, maxHeight: 38)
        .background(fill, in: Capsule())
        .contentShape(Capsule())
    }

    @ViewBuilder private var glyph: some View {
        switch phase {
        case .ready:
            Image(systemName: "mic.fill").font(.system(size: 16, weight: .medium))
        case .listening:
            RoundedRectangle(cornerRadius: 2.5, style: .continuous).frame(width: 12, height: 12)
        case .busy:
            ProgressView().controlSize(.small).tint(.white)
        }
    }

    /// White on the light red is 5.2:1 and on the dark red well above 4.5:1.
    private var fill: Color {
        switch phase {
        case .ready: pressed ? KeyFace.pressedFill : KeyFace.fill
        case .busy, .listening: colorScheme == .dark ? Theme.recordingFill : Theme.recording
        }
    }
}

/// The dictate pill. A tap starts, and a tap while listening finishes; holding it talks
/// until it is let go. One view for every phase, so a hold survives the pill changing.
private struct MicControl: View {
    enum Phase { case ready, busy, listening }

    let phase: Phase
    let prepare: () -> Void
    let compact: Bool
    let start: () -> Void
    let stop: () -> Void
    @State private var down = false
    @State private var holding = false
    @State private var hold: Task<Void, Never>?

    var body: some View {
        DictateFace(phase: phase, title: compact && phase == .ready ? nil : title, pressed: down)
            .gesture(
                DragGesture(minimumDistance: 0)
                    .onChanged { _ in press() }
                    .onEnded { _ in release() }
            )
            .accessibilityElement()
            .accessibilityLabel(Text(title))
            .accessibilityAddTraits(.isButton)
            .accessibilityAction { tap() }
            .accessibilityIdentifier(phase == .listening ? "keyboard-stop" : "keyboard-mic")
    }

    private var title: LocalizedStringKey {
        switch phase {
        case .ready: "dictation.start"
        case .busy: "dictation.finishing"
        case .listening: "keyboard.stop"
        }
    }

    private func press() {
        guard !down else { return }
        down = true
        prepare()
        guard phase == .ready else { return }
        hold = Task {
            try? await Task.sleep(for: .seconds(0.35))
            guard !Task.isCancelled else { return }
            holding = true
            start()
        }
    }

    private func release() {
        hold?.cancel()
        hold = nil
        down = false
        if holding {
            holding = false
            stop()
        } else {
            tap()
        }
    }

    private func tap() {
        switch phase {
        case .ready: start()
        case .listening: stop()
        case .busy: break
        }
    }
}

/// The path a swipe has drawn so far. It reads the trail itself, so a finger moving redraws
/// only the trail and not the keys under it.
private struct SwipeTrail: View {
    let model: TypingModel

    var body: some View {
        let points = model.trail
        Canvas { context, _ in
            guard let first = points.first else { return }
            var path = Path()
            path.move(to: first)
            points.dropFirst().forEach { path.addLine(to: $0) }
            context.stroke(
                path, with: .color(Theme.textPrimary.opacity(0.25)),
                style: StrokeStyle(lineWidth: 6, lineCap: .round, lineJoin: .round)
            )
        }
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}

/// Dictated text that started in another field, shown in place of the letter keys until
/// it is inserted here or discarded.
private struct DraftPanel: View {
    let text: String
    let insert: () -> Void
    let discard: () -> Void

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 8) {
                Text(text).font(.body).lineLimit(1...3)
                Text("keyboard.otherField").font(.footnote).foregroundStyle(Theme.textSecondary)
                HStack(spacing: 8) {
                    Button("keyboard.insert", action: insert)
                        .buttonStyle(.borderedProminent)
                        .foregroundStyle(.white)
                    Button("keyboard.discard", action: discard)
                        .buttonStyle(.bordered)
                        .tint(Theme.textSecondary)
                }
                .buttonBorderShape(.capsule)
                .frame(minHeight: 44)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, 10)
            .padding(.top, 8)
        }
        .scrollBounceBehavior(.basedOnSize)
        .clipped()
    }
}

/// UITextDocumentProxy's own `documentIdentifier` getter with the nullability it has in practice.
@objc private protocol OptionalDocumentIdentifier {
    var documentIdentifier: UUID? { get }
}
