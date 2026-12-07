import AppKit
import Carbon.HIToolbox
import Foundation

enum GlobalHotkeyError: LocalizedError {
    case invalidAccelerator

    var errorDescription: String? {
        switch self {
        case .invalidAccelerator:
            return "accelerator must be a string or null"
        }
    }
}

/// System-wide macOS hotkey manager backed by Carbon `RegisterEventHotKey`,
/// matching `electron/src/main/global-hotkey.ts` (`userData/global-hotkey.json`,
/// default `CommandOrControl+Shift+A`, `null` = disabled).
@MainActor
final class GlobalHotkeyManager {
    static let defaultAccelerator = "CommandOrControl+Shift+A"

    private let configPath: URL
    private let onTrigger: @MainActor () -> Void
    private var hotKeyRef: EventHotKeyRef?
    private var eventHandlerRef: EventHandlerRef?
    private(set) var accelerator: String?
    private(set) var lastError: String?

    private static var activeInstance: GlobalHotkeyManager?

    init(userDataDir: String, onTrigger: @escaping @MainActor () -> Void) {
        self.configPath = URL(fileURLWithPath: userDataDir).appendingPathComponent("global-hotkey.json")
        self.onTrigger = onTrigger
        self.accelerator = Self.readSavedAccelerator(from: configPath)
        Self.activeInstance = self
        installEventHandler()
        if let err = applyRegistration(self.accelerator) {
            self.lastError = err
            self.accelerator = nil
        }
    }

    func statePayload() -> [String: Any] {
        [
            "accelerator": accelerator ?? NSNull(),
            "error": lastError ?? NSNull(),
        ]
    }

    func setAccelerator(_ raw: Any?) throws -> [String: Any] {
        let next: String?
        if raw is NSNull {
            next = nil
        } else if let str = raw as? String {
            let trimmed = str.trimmingCharacters(in: .whitespacesAndNewlines)
            next = trimmed.isEmpty ? nil : trimmed
        } else {
            throw GlobalHotkeyError.invalidAccelerator
        }

        if let err = applyRegistration(next) {
            _ = applyRegistration(accelerator)
            return [
                "accelerator": accelerator ?? NSNull(),
                "error": err,
            ]
        }

        self.accelerator = next
        self.lastError = nil
        Self.saveAccelerator(next, to: configPath)
        return statePayload()
    }

    func unregisterAll() {
        if let ref = hotKeyRef {
            UnregisterEventHotKey(ref)
            hotKeyRef = nil
        }
        if let handler = eventHandlerRef {
            RemoveEventHandler(handler)
            eventHandlerRef = nil
        }
    }

    private func installEventHandler() {
        var spec = EventTypeSpec(eventClass: OSType(kEventClassKeyboard), eventKind: UInt32(kEventHotKeyPressed))
        let callback: EventHandlerUPP = { _, _, _ in
            DispatchQueue.main.async {
                GlobalHotkeyManager.activeInstance?.onTrigger()
            }
            return noErr
        }
        InstallEventHandler(GetApplicationEventTarget(), callback, 1, &spec, nil, &eventHandlerRef)
    }

    private func applyRegistration(_ accel: String?) -> String? {
        if let ref = hotKeyRef {
            UnregisterEventHotKey(ref)
            hotKeyRef = nil
        }
        guard let accel, !accel.isEmpty else { return nil }
        guard let parsed = Self.parseAccelerator(accel) else {
            return accel
        }
        let hotKeyID = EventHotKeyID(signature: OSType(0x41444B48), id: 1) // 'ADKH'
        var ref: EventHotKeyRef?
        let status = RegisterEventHotKey(
            parsed.keyCode,
            parsed.modifiers,
            hotKeyID,
            GetApplicationEventTarget(),
            0,
            &ref
        )
        if status == noErr, let ref {
            self.hotKeyRef = ref
            return nil
        }
        return accel
    }

    private static func readSavedAccelerator(from url: URL) -> String? {
        guard let data = try? Data(contentsOf: url),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return defaultAccelerator
        }
        if obj["accelerator"] is NSNull {
            return nil
        }
        if let s = obj["accelerator"] as? String {
            return s.isEmpty ? nil : s
        }
        return defaultAccelerator
    }

    private static func saveAccelerator(_ accel: String?, to url: URL) {
        let dir = url.deletingLastPathComponent()
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let payload: [String: Any] = ["accelerator": accel ?? NSNull()]
        if let data = try? JSONSerialization.data(withJSONObject: payload, options: []) {
            try? data.write(to: url)
        }
    }

    private static func isFunctionKeyToken(_ token: String) -> Bool {
        let lower = token.lowercased()
        guard lower.hasPrefix("f"), let num = Int(lower.dropFirst()) else { return false }
        return (1...24).contains(num)
    }

    static func parseAccelerator(_ raw: String) -> (keyCode: UInt32, modifiers: UInt32)? {
        let parts = raw.split(separator: "+").map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }.filter { !$0.isEmpty }
        guard let keyToken = parts.last else { return nil }
        var mods: UInt32 = 0
        for mod in parts.dropLast() {
            switch mod.lowercased() {
            case "commandorcontrol", "cmdorctrl", "command", "cmd", "super", "meta":
                mods |= UInt32(cmdKey)
            case "shift":
                mods |= UInt32(shiftKey)
            case "alt", "option", "opt":
                mods |= UInt32(optionKey)
            case "control", "ctrl":
                mods |= UInt32(controlKey)
            default:
                return nil
            }
        }
        guard (mods != 0 || isFunctionKeyToken(keyToken)), let keyCode = keyCodeForToken(keyToken) else { return nil }
        return (keyCode, mods)
    }

    static func keyCodeForToken(_ token: String) -> UInt32? {
        let map: [String: Int] = [
            "a": kVK_ANSI_A, "b": kVK_ANSI_B, "c": kVK_ANSI_C, "d": kVK_ANSI_D,
            "e": kVK_ANSI_E, "f": kVK_ANSI_F, "g": kVK_ANSI_G, "h": kVK_ANSI_H,
            "i": kVK_ANSI_I, "j": kVK_ANSI_J, "k": kVK_ANSI_K, "l": kVK_ANSI_L,
            "m": kVK_ANSI_M, "n": kVK_ANSI_N, "o": kVK_ANSI_O, "p": kVK_ANSI_P,
            "q": kVK_ANSI_Q, "r": kVK_ANSI_R, "s": kVK_ANSI_S, "t": kVK_ANSI_T,
            "u": kVK_ANSI_U, "v": kVK_ANSI_V, "w": kVK_ANSI_W, "x": kVK_ANSI_X,
            "y": kVK_ANSI_Y, "z": kVK_ANSI_Z,
            "0": kVK_ANSI_0, "1": kVK_ANSI_1, "2": kVK_ANSI_2, "3": kVK_ANSI_3,
            "4": kVK_ANSI_4, "5": kVK_ANSI_5, "6": kVK_ANSI_6, "7": kVK_ANSI_7,
            "8": kVK_ANSI_8, "9": kVK_ANSI_9,
            "space": kVK_Space, "return": kVK_Return, "enter": kVK_Return,
            "tab": kVK_Tab, "escape": kVK_Escape, "esc": kVK_Escape,
            "backspace": kVK_Delete, "delete": kVK_ForwardDelete,
            "up": kVK_UpArrow, "down": kVK_DownArrow, "left": kVK_LeftArrow, "right": kVK_RightArrow,
            "home": kVK_Home, "end": kVK_End, "pageup": kVK_PageUp, "pagedown": kVK_PageDown,
            "f1": kVK_F1, "f2": kVK_F2, "f3": kVK_F3, "f4": kVK_F4,
            "f5": kVK_F5, "f6": kVK_F6, "f7": kVK_F7, "f8": kVK_F8,
            "f9": kVK_F9, "f10": kVK_F10, "f11": kVK_F11, "f12": kVK_F12,
            "f13": kVK_F13, "f14": kVK_F14, "f15": kVK_F15, "f16": kVK_F16,
            "f17": kVK_F17, "f18": kVK_F18, "f19": kVK_F19, "f20": kVK_F20,
            "`": kVK_ANSI_Grave, "-": kVK_ANSI_Minus, "=": kVK_ANSI_Equal,
            "[": kVK_ANSI_LeftBracket, "]": kVK_ANSI_RightBracket, "\\": kVK_ANSI_Backslash,
            ";": kVK_ANSI_Semicolon, "'": kVK_ANSI_Quote, ",": kVK_ANSI_Comma,
            ".": kVK_ANSI_Period, "/": kVK_ANSI_Slash,
        ]
        return map[token.lowercased()].map { UInt32($0) }
    }
}
