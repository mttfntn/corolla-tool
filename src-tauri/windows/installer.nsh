; Included by Tauri's installer script. ffmpeg.exe and ffprobe.exe are nearly the same
; 106 MB file: with a compression window larger than that, the second is stored as a
; repeat of the first and the installer is about 27 MB smaller. If they outgrow the window
; only that saving is lost. 128 is too much: makensis, a 32-bit program, runs out of memory.
; Installing needs this much memory too.
SetCompressorDictSize 112
