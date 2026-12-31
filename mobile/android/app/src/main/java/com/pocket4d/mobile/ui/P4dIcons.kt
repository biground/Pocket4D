package com.pocket4d.mobile.ui

import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.StrokeJoin
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.graphics.vector.PathParser
import androidx.compose.ui.unit.dp

/**
 * Pocket4D Mobile · WO-188 Unified 46-Icon Vector Sprite
 * 1:1 geometric port of `wo188-mobile-redesign-opus.html`:
 * - 24×24 viewport grid
 * - 1.75dp stroke width, round caps & round joins
 * - Zero Emoji / unicode symbols (📌 / ▾ / ↻ / ✕ / ⑂) anywhere in UI chrome
 */
object P4dIcons {
    private val strokeBrush = SolidColor(Color.White)

    private fun strokeIcon(
        name: String,
        vararg paths: String,
        strokeWidth: Float = 1.75f,
    ): ImageVector = ImageVector.Builder(
        name = "P4d.$name",
        defaultWidth = 24.dp,
        defaultHeight = 24.dp,
        viewportWidth = 24f,
        viewportHeight = 24f,
    ).apply {
        for (d in paths) {
            addPath(
                pathData = PathParser().parsePathString(d).toNodes(),
                stroke = strokeBrush,
                strokeLineWidth = strokeWidth,
                strokeLineCap = StrokeCap.Round,
                strokeLineJoin = StrokeJoin.Round,
            )
        }
    }.build()

    private fun fillIcon(
        name: String,
        vararg paths: String,
    ): ImageVector = ImageVector.Builder(
        name = "P4d.$name",
        defaultWidth = 24.dp,
        defaultHeight = 24.dp,
        viewportWidth = 24f,
        viewportHeight = 24f,
    ).apply {
        for (d in paths) {
            addPath(
                pathData = PathParser().parsePathString(d).toNodes(),
                fill = strokeBrush,
            )
        }
    }.build()

    private fun circleD(cx: Float, cy: Float, r: Float): String =
        "M${cx - r} $cy A$r $r 0 1 0 ${cx + r} $cy A$r $r 0 1 0 ${cx - r} $cy Z"

    private fun roundRectD(x: Float, y: Float, w: Float, h: Float, r: Float): String {
        val rr = r.coerceAtMost(minOf(w / 2f, h / 2f))
        return "M${x + rr} $y H${x + w - rr} A$rr $rr 0 0 1 ${x + w} ${y + rr} " +
            "V${y + h - rr} A$rr $rr 0 0 1 ${x + w - rr} ${y + h} " +
            "H${x + rr} A$rr $rr 0 0 1 $x ${y + h - rr} " +
            "V${y + rr} A$rr $rr 0 0 1 ${x + rr} $y Z"
    }

    // 1. i-search
    val Search: ImageVector by lazy {
        strokeIcon("Search", circleD(10.75f, 10.75f, 6.75f), "M20 20L15.5 15.5")
    }

    // 2. i-chevron-left
    val ChevronLeft: ImageVector by lazy {
        strokeIcon("ChevronLeft", "M15 5L8 12L15 19")
    }

    // 3. i-chevron-right
    val ChevronRight: ImageVector by lazy {
        strokeIcon("ChevronRight", "M9.5 6L15.5 12L9.5 18")
    }

    // 4. i-chevron-down
    val ChevronDown: ImageVector by lazy {
        strokeIcon("ChevronDown", "M6 9.5L12 15.5L18 9.5")
    }

    // 5. i-chevron-up
    val ChevronUp: ImageVector by lazy {
        strokeIcon("ChevronUp", "M6 14.5L12 8.5L18 14.5")
    }

    // 6. i-x
    val X: ImageVector by lazy {
        strokeIcon("X", "M17.5 6.5L6.5 17.5", "M6.5 6.5L17.5 17.5")
    }

    // 7. i-check
    val Check: ImageVector by lazy {
        strokeIcon("Check", "M5 12.5L9.5 17L19 7.5")
    }

    // 8. i-check-circle
    val CheckCircle: ImageVector by lazy {
        strokeIcon("CheckCircle", circleD(12f, 12f, 9f), "M8.25 12.25L10.75 14.75L15.75 9.75")
    }

    // 9. i-plus
    val Plus: ImageVector by lazy {
        strokeIcon("Plus", "M12 5V19", "M5 12H19")
    }

    // 10. i-compose
    val Compose: ImageVector by lazy {
        strokeIcon(
            "Compose",
            "M4 20H8.5L19.25 9.25A3.18 3.18 0 0 0 14.75 4.75L4 15.5V20Z",
            "M13.5 6L18 10.5",
        )
    }

    // 11. i-pin
    val Pin: ImageVector by lazy {
        strokeIcon(
            "Pin",
            "M12 16.5V21",
            "M8.5 4H15.5L14.5 9.5L18 12.5V15H6V12.5L9.5 9.5L8.5 4Z",
        )
    }

    // 12. i-unpin
    val Unpin: ImageVector by lazy {
        strokeIcon(
            "Unpin",
            "M12 16.5V21",
            "M9.2 4H15.5L14.5 9.5L18 12.5V15H9",
            "M6 15.5V12.5L8.6 10.3",
            "M3.5 3.5L20.5 20.5",
        )
    }

    // 13. i-read (double checkmark)
    val Read: ImageVector by lazy {
        strokeIcon("Read", "M2.5 12.5L7 17L16 7.5", "M12 15.5L13.5 17L21.5 8.5")
    }

    // 14. i-unread
    val Unread: ImageVector by lazy {
        strokeIcon("Unread", "M20.5 12A8.5 8.5 0 1 1 12 3.5", circleD(18.5f, 5.5f, 2.5f))
    }

    // 15. i-archive
    val Archive: ImageVector by lazy {
        strokeIcon(
            "Archive",
            roundRectD(3f, 4f, 18f, 4.5f, 1.5f),
            "M5 8.5V18A2 2 0 0 0 7 20H17A2 2 0 0 0 19 18V8.5",
            "M10 12.5H14",
        )
    }

    // 16. i-branch
    val Branch: ImageVector by lazy {
        strokeIcon(
            "Branch",
            circleD(6.5f, 6f, 2.25f),
            circleD(6.5f, 18f, 2.25f),
            circleD(17.5f, 8f, 2.25f),
            "M6.5 8.25V15.75",
            "M17.5 10.25C17.5 13.75 14.5 15.25 9 16.5",
        )
    }

    // 17. i-arrow-up
    val ArrowUp: ImageVector by lazy {
        strokeIcon("ArrowUp", "M12 19V5.5", "M6 11.5L12 5.5L18 11.5", strokeWidth = 2.1f)
    }

    // 18. i-stop (solid rounded square)
    val Stop: ImageVector by lazy {
        fillIcon("Stop", roundRectD(7f, 7f, 10f, 10f, 2.25f))
    }

    // 19. i-copy
    val Copy: ImageVector by lazy {
        strokeIcon(
            "Copy",
            roundRectD(8.5f, 8.5f, 12f, 12f, 2.5f),
            "M15.5 8.5V6A2.5 2.5 0 0 0 13 3.5H6A2.5 2.5 0 0 0 3.5 6V13A2.5 2.5 0 0 0 6 15.5H8.5",
        )
    }

    // 20. i-maximize
    val Maximize: ImageVector by lazy {
        strokeIcon(
            "Maximize",
            "M14.5 4H20V9.5",
            "M20 4L14 10",
            "M9.5 20H4V14.5",
            "M4 20L10 14",
        )
    }

    // 21. i-expand-write
    val ExpandWrite: ImageVector by lazy {
        strokeIcon(
            "ExpandWrite",
            "M14 4H20V10",
            "M20 4L13.5 10.5",
            "M10 20H4V14",
            "M4 20L10.5 13.5",
        )
    }

    // 22. i-rotate
    val Rotate: ImageVector by lazy {
        strokeIcon(
            "Rotate",
            "M20 12A8 8 0 1 1 17.65 6.35L20 8.5",
            "M20 4V8.5H15.5",
        )
    }

    // 23. i-rotate-back
    val RotateBack: ImageVector by lazy {
        strokeIcon(
            "RotateBack",
            "M4 12A8 8 0 1 0 6.35 6.35L4 8.5",
            "M4 4V8.5H8.5",
        )
    }

    // 24. i-image
    val Image: ImageVector by lazy {
        strokeIcon(
            "Image",
            roundRectD(3f, 4f, 18f, 16f, 3f),
            circleD(9f, 9.75f, 1.75f),
            "M21 15.5L16.25 10.75L6.5 20",
        )
    }

    // 25. i-clip
    val Clip: ImageVector by lazy {
        strokeIcon(
            "Clip",
            "M20.5 11.5L12.25 19.75A5 5 0 0 1 5.18 12.68L13.78 4.08A3.33 3.33 0 0 1 18.49 8.79L9.89 17.39A1.67 1.67 0 0 1 7.53 15.03L15.43 7.13",
        )
    }

    // 26. i-slash
    val Slash: ImageVector by lazy {
        strokeIcon("Slash", roundRectD(3.5f, 3.5f, 17f, 17f, 5f), "M14.25 7.5L9.75 16.5")
    }

    // 27. i-link
    val Link: ImageVector by lazy {
        strokeIcon(
            "Link",
            "M10 14A4.5 4.5 0 0 0 16.36 14L19.54 10.82A4.5 4.5 0 0 0 13.18 4.46L12.12 5.52",
            "M14 10A4.5 4.5 0 0 0 7.64 10L4.46 13.18A4.5 4.5 0 0 0 10.82 19.54L11.88 18.48",
        )
    }

    // 28. i-person
    val Person: ImageVector by lazy {
        strokeIcon("Person", circleD(12f, 8f, 4f), "M4.5 20.5A7.5 7.5 0 0 1 19.5 20.5")
    }

    // 29. i-chat
    val Chat: ImageVector by lazy {
        strokeIcon(
            "Chat",
            "M20.5 11.75A8.25 8.25 0 0 1 8.37 19.03L3.75 20.25L4.95 15.85A8.25 8.25 0 1 1 20.5 11.75Z",
        )
    }

    // 30. i-reader
    val Reader: ImageVector by lazy {
        strokeIcon(
            "Reader",
            "M3 5.5H8.5A3.5 3.5 0 0 1 12 9V20A2.75 2.75 0 0 0 9.25 17.25H3Z",
            "M21 5.5H15.5A3.5 3.5 0 0 0 12 9V20A2.75 2.75 0 0 1 14.75 17.25H21Z",
        )
    }

    // 31. i-monitor
    val Monitor: ImageVector by lazy {
        strokeIcon(
            "Monitor",
            roundRectD(2.75f, 4f, 18.5f, 12.5f, 2.5f),
            "M8.5 20.5H15.5",
            "M12 16.5V20.5",
        )
    }

    // 32. i-laptop
    val Laptop: ImageVector by lazy {
        strokeIcon(
            "Laptop",
            roundRectD(4.5f, 5f, 15f, 10.5f, 2f),
            "M2.5 19.25H21.5",
        )
    }

    // 33. i-server
    val Server: ImageVector by lazy {
        strokeIcon(
            "Server",
            roundRectD(3f, 4f, 18f, 16f, 3f),
            "M7.5 9.5L10.25 12L7.5 14.5",
            "M13 15H16.5",
        )
    }

    // 34. i-scan
    val Scan: ImageVector by lazy {
        strokeIcon(
            "Scan",
            "M4 8.5V6.5A2.5 2.5 0 0 1 6.5 4H8.5",
            "M15.5 4H17.5A2.5 2.5 0 0 1 20 6.5V8.5",
            "M20 15.5V17.5A2.5 2.5 0 0 1 17.5 20H15.5",
            "M8.5 20H6.5A2.5 2.5 0 0 1 4 17.5V15.5",
            "M8 12H16",
        )
    }

    // 35. i-plus-circle
    val PlusCircle: ImageVector by lazy {
        strokeIcon("PlusCircle", circleD(12f, 12f, 9f), "M12 8.25V15.75", "M8.25 12H15.75")
    }

    // 36. i-sun
    val Sun: ImageVector by lazy {
        strokeIcon(
            "Sun",
            circleD(12f, 12f, 4f),
            "M12 2.75V4.25",
            "M12 19.75V21.25",
            "M4.75 4.75L5.81 5.81",
            "M18.19 18.19L19.25 19.25",
            "M2.75 12H4.25",
            "M19.75 12H21.25",
            "M4.75 19.25L5.81 18.19",
            "M18.19 5.81L19.25 4.75",
        )
    }

    // 37. i-moon
    val Moon: ImageVector by lazy {
        strokeIcon(
            "Moon",
            "M20 14.25A8.25 8.25 0 0 1 9.75 4A8.25 8.25 0 1 0 20 14.25Z",
        )
    }

    // 38. i-info
    val Info: ImageVector by lazy {
        strokeIcon("Info", circleD(12f, 12f, 9f), "M12 11V16.25", "M12 7.75H12.01")
    }

    // 39. i-swipe
    val Swipe: ImageVector by lazy {
        strokeIcon("Swipe", "M11 17L6 12L11 7", "M18 17L13 12L18 7")
    }

    // 40. i-reset
    val Reset: ImageVector by lazy {
        strokeIcon("Reset", "M4 12A8 8 0 1 0 6.35 6.35L4 8.5", "M4 4V8.5H8.5")
    }

    // 41. i-folder
    val Folder: ImageVector by lazy {
        strokeIcon(
            "Folder",
            "M3 7.5A2.5 2.5 0 0 1 5.5 5H9.25L11.25 7.25H18.5A2.5 2.5 0 0 1 21 9.75V17.5A2.5 2.5 0 0 1 18.5 20H5.5A2.5 2.5 0 0 1 3 17.5Z",
        )
    }

    // 42. i-file
    val File: ImageVector by lazy {
        strokeIcon(
            "File",
            "M13.5 3H7.5A2.5 2.5 0 0 0 5 5.5V18.5A2.5 2.5 0 0 0 7.5 21H16.5A2.5 2.5 0 0 0 19 18.5V8.5Z",
            "M13.5 3V8.5H19",
        )
    }

    // 43. i-lock
    val Lock: ImageVector by lazy {
        strokeIcon(
            "Lock",
            roundRectD(4.5f, 10.5f, 15f, 10f, 2.5f),
            "M8 10.5V8A4 4 0 0 1 16 8V10.5",
        )
    }

    // 44. i-trash
    val Trash: ImageVector by lazy {
        strokeIcon(
            "Trash",
            "M4 7H20",
            "M9 7V5A1.5 1.5 0 0 1 10.5 3.5H13.5A1.5 1.5 0 0 1 15 5V7",
            "M6.5 7L7.5 19A2 2 0 0 0 9.5 21H14.5A2 2 0 0 0 16.5 19L17.5 7",
            "M10 11V17",
            "M14 11V17",
        )
    }

    // 45. i-sliders
    val Sliders: ImageVector by lazy {
        strokeIcon(
            "Sliders",
            "M4 7H9",
            "M13 7H20",
            circleD(11f, 7f, 2f),
            "M4 12H15",
            "M19 12H20",
            circleD(17f, 12f, 2f),
            "M4 17H7",
            "M11 17H20",
            circleD(9f, 17f, 2f),
        )
    }

    // 46. i-filter
    val Filter: ImageVector by lazy {
        strokeIcon("Filter", "M4 6H20", "M7 12H17", "M10 18H14")
    }

    // Extended 1.75dp-stroke status icons for WO-198 watch/stall/timer event cards
    val XCircle: ImageVector by lazy {
        strokeIcon("XCircle", circleD(12f, 12f, 9f), "M9 9L15 15", "M15 9L9 15")
    }

    val SlashCircle: ImageVector by lazy {
        strokeIcon("SlashCircle", circleD(12f, 12f, 9f), "M5.64 5.64L18.36 18.36")
    }

    val Clock: ImageVector by lazy {
        strokeIcon("Clock", circleD(12f, 12f, 9f), "M12 7.5V12L15 14")
    }

    // Extended 1.75dp-stroke download icon for WO-199 in-app self-update
    val Download: ImageVector by lazy {
        strokeIcon(
            "Download",
            "M12 4.5V15",
            "M7.5 10.5L12 15L16.5 10.5",
            "M4.5 16.5V18A2 2 0 0 0 6.5 20H17.5A2 2 0 0 0 19.5 18V16.5",
        )
    }

    /** Authoritative registry of all 46 unified 1.75dp-stroke vector icons. */
    val all: List<ImageVector> by lazy {
        listOf(
            Search, ChevronLeft, ChevronRight, ChevronDown, ChevronUp, X,
            Check, CheckCircle, Plus, Compose, Pin, Unpin,
            Read, Unread, Archive, Branch, ArrowUp, Stop,
            Copy, Maximize, ExpandWrite, Rotate, RotateBack, Image,
            Clip, Slash, Link, Person, Chat, Reader,
            Monitor, Laptop, Server, Scan, PlusCircle, Sun,
            Moon, Info, Swipe, Reset, Folder, File,
            Lock, Trash, Sliders, Filter,
        )
    }
}
