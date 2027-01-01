-- BondSmith tab in Word for Mac. Word's macros may run other programs only through a script in
-- ~/Library/Application Scripts/com.microsoft.Word; "Install Word tab.command" puts this one there.
-- The call is "command<tab>a<tab>b"; the answer is "" when all went well, or what was asked for, or a message.
property appPath : "__APP__"

on bondsmith(p)
	set AppleScript's text item delimiters to tab
	set parts to text items of p
	set AppleScript's text item delimiters to ""
	set cmd to item 1 of parts
	set a to item 2 of parts
	set b to item 3 of parts
	set xdir to (POSIX path of (path to home folder)) & "Library/Group Containers/UBF8T346G9.Office/BondSmith/"
	set cli to appPath & "/Contents/MacOS/bondsmith-desktop"
	try
		if cmd is "dir" then
			-- what was opened days ago is cleared away
			do shell script "mkdir -p " & quoted form of xdir & " && cd " & quoted form of xdir & " && find . -maxdepth 1 -type f \\( -name '*.bsword' -o -name '*.png' -o -name '*.tag' -o -name '*.part' -o -name '*.docx' \\) -mtime +2 -delete; true"
			return xdir
		end if
		if cmd is "has" then
			-- a saved document (a) with at least one spectrum picture in it?
			return do shell script "if unzip -p " & quoted form of a & " 'word/media/*.png' 2>/dev/null | LC_ALL=C grep -q bsStPK; then echo yes; else echo no; fi"
		end if
		-- ids name files and come from a picture's alt text
		set theId to a
		if cmd is "find" then set theId to b
		if not my plainId(theId) then return "BondSmith could not do this: the picture's id is not a plain name."
		set f to xdir & theId & ".bsword"
		if cmd is "done" then
			do shell script "rm -f " & quoted form of (xdir & theId & ".tag")
			return ""
		end if
		if cmd is "find" then
			-- the picture with this id, taken from the saved document (a)
			do shell script "mkdir -p " & quoted form of xdir
			set r to do shell script quoted form of cli & " --word-picture " & quoted form of a & " " & quoted form of ("[BS:" & theId & "]") & " " & quoted form of f & " >/dev/null 2>&1; echo $?"
			if r is "3" then return "none"
			if r is not "0" then return "BondSmith could not read the picture from the document. Save the document, then try again."
		end if
		do shell script "open -a " & quoted form of appPath & " " & quoted form of f
		return ""
	on error e
		return "BondSmith could not do this: " & e
	end try
end bondsmith

on plainId(s)
	if (count of s) < 1 or (count of s) > 64 then return false
	repeat with c in characters of s
		if "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-" does not contain (c as text) then return false
	end repeat
	return true
end plainId
