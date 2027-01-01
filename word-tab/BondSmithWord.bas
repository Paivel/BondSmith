Attribute VB_Name = "BondSmithWord"
' BondSmith tab in Word for Mac. A spectrum picture made by BondSmith holds the spectrum itself; a double-click on it (or
' Edit spectrum on the tab) opens it in BondSmith, and Update in Word there puts the new picture in the same place.
' Other pictures keep what Word does with them.
'
' Pictures pass through the folder "BondSmith" in Office's own folder, which both programs can read:
'   <id>.bsword   the picture from the document (base64), for BondSmith
'   <id>.png      the new picture, for Word
'   <id>.tag      what to do with it: BSPEC1 SIZE <height ratio>, or BSPEC1 NEW (at the cursor)
' The id is kept in the picture's alt text as [BS:id].
Option Explicit

Private Const TTL As String = "BondSmith"
Private BSEvents As BondSmithEvents
Private BSDir As String
Private BSBusy As Boolean

' ---------- start ----------

Public Sub AutoExec()
    Listen
End Sub

Public Sub BS_Load(ribbon As Object)
    Listen
End Sub

' The listening starts with Word and again with every button and every picture that comes back, in case Word dropped it.
' There is no timer for it: Word keeps one timer for all templates, so it would stop that of another tab.
Private Sub Listen()
    On Error Resume Next
    If BSEvents Is Nothing Then Set BSEvents = New BondSmithEvents
    If BSEvents.App Is Nothing Then Set BSEvents.App = Application
End Sub

' ---------- the tab ----------

Public Sub BS_Edit(control As Object)
    BondSmithEdit
End Sub

Public Sub BS_Update(control As Object)
    TakePictures True
End Sub

Public Sub BondSmithEdit()
    Listen
    If Documents.Count = 0 Then Exit Sub
    If Not BS_DoubleClick(Selection) Then
        MsgBox "Click a spectrum picture from BondSmith once to select it, then press Edit spectrum.", vbInformation, TTL
    End If
End Sub

' BondSmith calls this one
Public Sub BondSmithUpdate()
    Listen
    TakePictures False
End Sub

' ---------- from Word to BondSmith ----------

' True when the picture has a spectrum in it, which now opens in BondSmith
Public Function BS_DoubleClick(Sel As Object) As Boolean
#If Mac Then
    Dim s As Object, x As String, id As String, r As String, docPath As String, f As String
    Set s = PictureOf(Sel)
    If s Is Nothing Then
        BS_DoubleClick = FloatingSpectrum(Sel)
        Exit Function
    End If
    x = PictureData(s.Range)
    If x = "" Then
        ' Word did not give the picture: look for it in the saved document
        docPath = SavedPath(s.Range.Document)
        If docPath = "" Then Exit Function
        If AskHelper("has", docPath, "") <> "yes" Then Exit Function
        id = PictureId(s)
        On Error Resume Next
        s.Range.Document.Save
        On Error GoTo 0
        r = AskHelper("find", docPath, id)
        If r = "none" Then Exit Function
    ElseIf x = "-" Then
        Exit Function
    Else
        id = PictureId(s)
        f = ExchangeDir()
        If f = "" Then Exit Function
        If Not WriteText(f & id & ".bsword", x) Then
            MsgBox "Word could not hand the picture to BondSmith.", vbExclamation, TTL
            BS_DoubleClick = True
            Exit Function
        End If
        r = AskHelper("edit", id, "")
    End If
    If r <> "" Then MsgBox r, vbExclamation, TTL
    BS_DoubleClick = True
#End If
End Function

' the picture in line with the text that is selected
Private Function PictureOf(Sel As Object) As Object
    On Error Resume Next
    If Sel.InlineShapes.Count > 0 Then Set PictureOf = Sel.InlineShapes(1): Exit Function
    If Sel.Range.InlineShapes.Count > 0 Then Set PictureOf = Sel.Range.InlineShapes(1)
End Function

' a spectrum with text wrapped around it: a new picture could not take its place
Private Function FloatingSpectrum(Sel As Object) As Boolean
    Dim n As Long, x As String
    On Error Resume Next
    n = Sel.ShapeRange.Count
    If n = 0 Then Exit Function
    x = PictureData(Sel.ShapeRange(1).Anchor.Paragraphs(1).Range)
    On Error GoTo 0
    If x = "" Or x = "-" Then Exit Function
    MsgBox "To edit this spectrum, set the picture In Line with Text first (Wrap Text).", vbInformation, TTL
    FloatingSpectrum = True
End Function

' the PNG with a spectrum in this range, as base64 text; "-" when there is none, "" when Word does not give its pictures.
' The mark is the name of BondSmith's part of the picture with the start of its data (bsStPK), in the three ways base64
' can write it.
Private Function PictureData(r As Object) As String
    Dim x As String, i As Long, a As Long, b As Long
    On Error Resume Next
    x = r.WordOpenXML
    On Error GoTo 0
    If InStr(x, "binaryData") = 0 Then Exit Function
    x = Replace(Replace(x, vbCr, ""), vbLf, "")
    PictureData = "-"
    i = InStr(1, x, "YnNTdFBLAw", vbBinaryCompare)
    If i = 0 Then i = InStr(1, x, "JzU3RQSwME", vbBinaryCompare)
    If i = 0 Then i = InStr(1, x, "ic1N0UEsDB", vbBinaryCompare)
    If i = 0 Then Exit Function
    a = InStrRev(x, ">", i)
    b = InStr(i, x, "<")
    If a = 0 Or b = 0 Then Exit Function
    PictureData = Replace(Mid$(x, a + 1, b - a - 1), " ", "")
End Function

' the document's file when it is saved on this computer as .docx
Private Function SavedPath(d As Object) As String
    On Error Resume Next
    If d.Path = "" Or InStr(d.FullName, "://") > 0 Then Exit Function
    If LCase$(Right$(d.FullName, 5)) = ".docx" Then SavedPath = d.FullName
End Function

' the id in the picture's alt text; a new one when there is none, or when a copy of the picture has the same
Private Function PictureId(s As Object) As String
    Dim a As String, i As Long, j As Long, id As String
    a = s.AlternativeText
    i = InStr(a, "[BS:")
    If i > 0 Then
        j = InStr(i, a, "]")
        If j > i Then
            id = Mid$(a, i + 4, j - i - 4)
            If PlainId(id) Then
                If CountKey("[BS:" & id & "]") = 1 Then PictureId = id: Exit Function
            End If
            a = Trim$(Left$(a, i - 1) & Mid$(a, j + 1))
        End If
    End If
    Randomize
    PictureId = Format$(Now, "yymmddhhnnss") & CStr(Int(Rnd * 9000) + 1000)
    s.AlternativeText = Trim$(a & " [BS:" & PictureId & "]")
End Function

' ids name files and come from alt text, which may be someone else's: 1 to 64 letters, digits, _ or -
Private Function PlainId(id As String) As Boolean
    PlainId = Len(id) >= 1 And Len(id) <= 64 And Not id Like "*[!A-Za-z0-9_-]*"
End Function

Private Function CountKey(key As String) As Long
    Dim d As Object, s As Object, a As String
    On Error Resume Next
    For Each d In Documents
        For Each s In d.InlineShapes
            a = ""
            a = s.AlternativeText
            If InStr(a, key) > 0 Then CountKey = CountKey + 1
        Next s
    Next d
End Function

' ---------- from BondSmith to Word ----------

Private Sub TakePictures(say As Boolean)
#If Mac Then
    Dim dirName As String, f As String, ids As String, list() As String, i As Long, n As Long, tag As String
    If BSBusy Then Exit Sub
    BSBusy = True
    On Error GoTo Finish
    dirName = ExchangeDir()
    If dirName = "" Then GoTo Finish
    f = Dir$(dirName, vbNormal)
    Do While f <> ""
        If LCase$(Right$(f, 4)) = ".tag" Then ids = ids & Left$(f, Len(f) - 4) & vbTab
        f = Dir$()
    Loop
    If ids <> "" Then
        list = Split(ids, vbTab)
        For i = LBound(list) To UBound(list)
            If list(i) <> "" And PlainId(list(i)) Then
                tag = ReadText(dirName & list(i) & ".tag")
                ' the tag goes first: whatever happens next, the same picture is not put in twice
                Forget dirName, list(i)
                If Left$(tag, 7) = "BSPEC1 " Then
                    If Mid$(tag, 8, 3) = "NEW" Then
                        If PutNew(dirName, list(i)) Then n = n + 1
                    ElseIf PutBack(dirName, list(i), Val(Mid$(tag, 13))) Then
                        n = n + 1
                    End If
                End If
            End If
        Next i
    End If
    If say And n = 0 Then MsgBox "No spectrum is waiting: press Update in Word or To Word in BondSmith first.", vbInformation, TTL
Finish:
    If Err.Number <> 0 And say Then MsgBox "Word could not take the picture: " & Err.Description, vbExclamation, TTL
    BSBusy = False
#End If
End Sub

Private Sub Forget(dirName As String, id As String)
    Dim still As String
    On Error Resume Next
    Kill dirName & id & ".tag"
    still = Dir$(dirName & id & ".tag")
    If still <> "" Then AskHelper "done", id, ""
End Sub

Private Function NewPicture(d As Object, r As Object, f As String) As Object
    On Error Resume Next
    Set NewPicture = d.InlineShapes.AddPicture(FileName:=f, LinkToFile:=False, SaveWithDocument:=True, Range:=r)
    If NewPicture Is Nothing Then MsgBox "Word could not put the new picture in.", vbExclamation, TTL
End Function

' the new picture in place of the one with this id: the same width and alt text, the height as the new figure needs
Private Function PutBack(dirName As String, id As String, ratio As Double) As Boolean
    Dim d As Object, s As Object, n As Object, r As Object, key As String, a As String, w As Single, h As Single
    key = "[BS:" & id & "]"
    If ratio <= 0 Then ratio = 1
    For Each d In Documents
        For Each s In d.InlineShapes
            a = s.AlternativeText
            If InStr(a, key) > 0 Then
                w = s.Width
                h = s.Height * ratio
                Set r = s.Range
                r.Collapse 1
                Set n = NewPicture(d, r, dirName & id & ".png")
                If n Is Nothing Then Exit Function
                SizeTo n, w, h
                n.AlternativeText = a
                s.Delete
                PutBack = True
                Exit Function
            End If
        Next s
    Next d
    MsgBox "The picture this spectrum came from is not in an open document. Open that document, then press Update in Word again.", vbInformation, TTL
End Function

Private Function PutNew(dirName As String, id As String) As Boolean
    Dim n As Object, r As Object
    If Documents.Count = 0 Then
        MsgBox "Open a Word document first, then press To Word again.", vbInformation, TTL
        Exit Function
    End If
    Set r = Selection.Range
    r.Collapse 0
    Set n = NewPicture(ActiveDocument, r, dirName & id & ".png")
    If n Is Nothing Then Exit Function
    SizeTo n, n.Width, n.Height
    n.AlternativeText = "[BS:" & id & "]"
    PutNew = True
End Function

' width w and height h, smaller (in proportion) when w is wider than the text between the margins
Private Sub SizeTo(n As Object, ByVal w As Single, ByVal h As Single)
    Dim maxW As Single
    On Error Resume Next
    With n.Range.Sections(1).PageSetup
        maxW = .PageWidth - .LeftMargin - .RightMargin - .Gutter
    End With
    If maxW > 0 And w > maxW Then h = h * maxW / w: w = maxW
    n.LockAspectRatio = 0
    n.Width = w
    n.Height = h
    n.LockAspectRatio = -1
End Sub

' ---------- files and the helper ----------

Private Function WriteText(f As String, t As String) As Boolean
    Dim n As Integer
    On Error Resume Next
    n = FreeFile
    Open f For Output As #n
    Print #n, t
    Close #n
    WriteText = (Err.Number = 0)
End Function

Private Function ReadText(f As String) As String
    Dim n As Integer, t As String
    On Error Resume Next
    n = FreeFile
    Open f For Input As #n
    Line Input #n, t
    Close #n
    ReadText = t
End Function

Private Function ExchangeDir() As String
    Dim t As String
    If BSDir = "" Then
        t = AskHelper("dir", "", "")
        If Left$(t, 1) = "/" Then BSDir = t
    End If
    ExchangeDir = BSDir
End Function

#If Mac Then
' Word on a Mac may run other programs only through a script in ~/Library/Application Scripts/com.microsoft.Word
Private Function AskHelper(cmd As String, a As String, b As String) As String
    On Error Resume Next
    AskHelper = AppleScriptTask("BondSmith.applescript", "bondsmith", cmd & vbTab & a & vbTab & b)
    If Err.Number <> 0 Then AskHelper = "BondSmith is not connected to Word. Run ""Install Word tab.command"" again."
End Function
#Else
Private Function AskHelper(cmd As String, a As String, b As String) As String
    AskHelper = "The BondSmith tab works in Word for Mac."
End Function
#End If
