// Prints the HUD's screen rect as "x,y,w,h" in top-left global points,
// which is the form screencapture -R wants. Takes the app's pid, so it cannot
// measure another Lookit. Used by verify-hud-not-captured.sh.
import AppKit

guard CommandLine.arguments.count == 2, let pid = Int(CommandLine.arguments[1]) else {
    FileHandle.standardError.write(Data("usage: hud-frame.swift <pid>\n".utf8))
    exit(2)
}

let infos =
    CGWindowListCopyWindowInfo([.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID)
    as? [[String: Any]] ?? []

for info in infos where (info[kCGWindowOwnerPID as String] as? Int) == pid {
    guard let b = info[kCGWindowBounds as String] as? [String: Any],
        let x = b["X"] as? Double, let y = b["Y"] as? Double,
        let w = b["Width"] as? Double, let h = b["Height"] as? Double,
        // Prewarmed, the HUD is on screen but invisible until it may show.
        let alpha = info[kCGWindowAlpha as String] as? Double, alpha > 0,
        // The menubar item is a window too, and a narrow one.
        w >= 200
    else { continue }
    print("\(Int(x)),\(Int(y)),\(Int(w)),\(Int(h))")
    exit(0)
}

FileHandle.standardError.write(Data("no HUD on screen\n".utf8))
exit(1)
