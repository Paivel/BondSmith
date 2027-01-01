#!/usr/bin/env python3
"""Builds "BondSmith.dotm", a Word template that adds a BondSmith tab to Word for Mac. It goes into Word's Startup folder.

The template (Office Open XML, ECMA-376), the tab ([MS-CUSTOMUI]) and the macro project ([MS-OVBA] in an [MS-CFB] file) are
written here from BondSmithWord.bas and BondSmithEvents.cls. The project holds the source only, with no compiled code, and
says so by its version FFFF ([MS-OVBA] 2.3.4.1), so Word compiles the source when it loads the template.

usage: python3 make_dotm.py [out.dotm]
"""
import os, struct, sys, zipfile

HERE = os.path.dirname(os.path.abspath(__file__))
PROJECT_ID = '{6B1D0A52-3C0E-4E0B-9B0C-7C1A5E7F9D21}'
REL = 'http://schemas.openxmlformats.org/officeDocument/2006/relationships'
PKG = 'http://schemas.openxmlformats.org/package/2006'
XML = '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'

# ---------- [MS-OVBA] ----------
def compress(data):
    """2.4.1: chunks of 4096 bytes, each a run of literals and back references"""
    out = bytearray(b'\x01')
    for at in range(0, len(data), 4096):
        chunk, body, p, seen = data[at:at + 4096], bytearray(), 0, {}
        while p < len(chunk):
            flags, tokens = 0, bytearray()
            for bit in range(8):
                if p >= len(chunk): break
                bits = max(4, (p - 1).bit_length()) if p else 4
                best, where = 0, 0
                for q in reversed(seen.get(chunk[p:p + 3], [])[-64:]):
                    n = 3
                    while p + n < len(chunk) and n < (0xFFFF >> bits) + 3 and chunk[q + n] == chunk[p + n]: n += 1
                    if n > best: best, where = n, q
                step = best if best >= 3 else 1
                if best >= 3:
                    flags |= 1 << bit
                    tokens += struct.pack('<H', (p - where - 1) << (16 - bits) | best - 3)
                else:
                    tokens.append(chunk[p])
                for k in range(p, p + step): seen.setdefault(chunk[k:k + 3], []).append(k)
                p += step
            body.append(flags); body += tokens
        if len(body) > 4096:  # only a full chunk may be stored as it is
            assert len(chunk) == 4096
            out += struct.pack('<H', 0x3FFF) + chunk
        else:
            out += struct.pack('<H', 0xB000 | len(body) - 1) + body
    return bytes(out)

def obfuscate(data, seed):
    """2.4.3.2: the protection fields of the PROJECT stream (here: not protected, visible)"""
    key = sum(PROJECT_ID.encode('ascii')) & 0xFF
    out = [seed, seed ^ 2, seed ^ key]
    plain, enc1, enc2 = key, seed ^ key, seed ^ 2
    for b in [7] * ((seed & 6) // 2) + list(struct.pack('<I', len(data))) + list(data):
        c = b ^ (enc2 + plain & 0xFF)
        out.append(c)
        enc2, enc1, plain = enc1, c, b
    return bytes(out).hex().upper()

def record(kind, data): return struct.pack('<HI', kind, len(data)) + data

def project(modules):
    """the streams of the project; modules: (name, kind, source), kind 'Document', 'Module' or 'Class'"""
    u = lambda s: s.encode('utf-16-le')
    libid = b'*\\G{2DF8D04C-5BFA-101B-BDE5-00AA0044DE52}#2.0#0##Microsoft Office 16.0 Object Library'
    d = (record(1, struct.pack('<I', 3)) + record(2, struct.pack('<I', 0x409)) + record(0x14, struct.pack('<I', 0x409))
         + record(3, struct.pack('<H', 1252)) + record(4, b'Project') + record(5, b'') + record(0x40, b'') + record(6, b'')
         + record(0x3D, b'') + record(7, bytes(4)) + record(8, bytes(4)) + struct.pack('<HIIH', 9, 4, 1, 1)
         + record(0xC, b'') + record(0x3C, b'')
         + record(0x16, b'Office') + record(0x3E, u('Office')) + record(0xD, struct.pack('<I', len(libid)) + libid + bytes(6))
         + record(0xF, struct.pack('<H', len(modules))) + record(0x13, b'\xff\xff'))
    for name, kind, _ in modules:
        n = name.encode('ascii')
        d += (record(0x19, n) + record(0x47, u(name)) + record(0x1A, n) + record(0x32, u(name)) + record(0x1C, b'')
              + record(0x48, b'') + record(0x31, bytes(4)) + record(0x1E, bytes(4)) + record(0x2C, b'\xff\xff')
              + record(0x21 if kind == 'Module' else 0x22, b'') + record(0x2B, b''))
    d += record(0x10, b'')
    text = 'ID="%s"\r\n' % PROJECT_ID
    for name, kind, _ in modules: text += '%s=%s%s\r\n' % (kind, name, '/&H00000000' if kind == 'Document' else '')
    text += ('Name="Project"\r\nHelpContextID="0"\r\nVersionCompatible32="393222000"\r\nCMG="%s"\r\nDPB="%s"\r\nGC="%s"\r\n\r\n'
             '[Host Extender Info]\r\n&H00000001={3832D640-CF90-11CF-8E43-00A0C911005A};VBE;&H00000000\r\n\r\n[Workspace]\r\n'
             % (obfuscate(bytes(4), 0xF0), obfuscate(b'\0', 0xE0), obfuscate(b'\xff', 0xD0)))
    for name, _, _ in modules: text += '%s=0, 0, 0, 0, C\r\n' % name
    vba = {name: compress(src.encode('ascii')) for name, _, src in modules}
    vba.update({'dir': compress(d), '_VBA_PROJECT': b'\xcc\x61\xff\xff\x00\x00\x00'})
    return {'VBA': vba, 'PROJECT': text.encode('ascii'),
            'PROJECTwm': b''.join(n.encode() + b'\0' + u(n) + b'\0\0' for n, _, _ in modules) + b'\0\0'}

# ---------- [MS-CFB] ----------
def compound_file(tree):
    END, FREE, NONE = 0xFFFFFFFE, 0xFFFFFFFF, 0xFFFFFFFF
    order = lambda name: (len(name), name.upper())  # 2.6.4: shorter first
    entries = [dict(name='Root Entry', type=5, data=b'', child=NONE)]
    def add(folder):
        ids = []
        for name in sorted(folder, key=order):
            v = folder[name]; i = len(entries); ids.append(i)
            entries.append(dict(name=name, type=1 if isinstance(v, dict) else 2, data=b'' if isinstance(v, dict) else v, child=NONE))
            if isinstance(v, dict): entries[i]['child'] = add(v)
        def balance(lo, hi):  # all black: every path has the same number of them or one less
            if lo >= hi: return NONE
            mid = (lo + hi) // 2
            entries[ids[mid]].update(left=balance(lo, mid), right=balance(mid + 1, hi))
            return ids[mid]
        return balance(0, len(ids))
    entries[0]['child'] = add(tree)
    sectors, fat, mini, minifat = [], [], bytearray(), []
    def store(data):
        if not data: return END
        first = len(sectors)
        for p in range(0, len(data), 512):
            sectors.append(data[p:p + 512].ljust(512, b'\0')); fat.append(len(sectors))
        fat[-1] = END
        return first
    for e in entries[1:]:
        n = len(e['data'])
        if e['type'] != 2 or n == 0: e['start'] = 0 if e['type'] == 1 else END
        elif n < 4096:
            e['start'] = len(minifat); k = -(-n // 64)
            minifat += [len(minifat) + j + 1 for j in range(k - 1)] + [END]
            mini += e['data'].ljust(k * 64, b'\0')
        else: e['start'] = store(e['data'])
    entries[0]['data'] = bytes(mini); entries[0]['start'] = store(bytes(mini))
    while len(minifat) % 128: minifat.append(FREE)
    minifat_at = store(struct.pack('<%dI' % len(minifat), *minifat))
    raw = b''
    for e in entries:
        name = (e['name'] + '\0').encode('utf-16-le')
        raw += (name.ljust(64, b'\0') + struct.pack('<HBBIII', len(name), e['type'], 1, e.get('left', NONE), e.get('right', NONE), e['child'])
                + bytes(36) + struct.pack('<IQ', e['start'], len(e['data'])))
    while len(raw) % 512: raw += bytes(68) + struct.pack('<III', NONE, NONE, NONE) + bytes(48)
    dir_at = store(raw)
    count = 1
    while count * 128 < len(fat) + count: count += 1
    assert count <= 109
    fat_at = list(range(len(fat), len(fat) + count)); fat += [0xFFFFFFFD] * count
    while len(fat) % 128: fat.append(FREE)
    head = (b'\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1' + bytes(16) + struct.pack('<HHHHH', 0x3E, 3, 0xFFFE, 9, 6) + bytes(6)
            + struct.pack('<IIIIIIIII', 0, count, dir_at, 0, 4096, minifat_at, len(minifat) // 128, END, 0)
            + struct.pack('<109I', *(fat_at + [FREE] * (109 - count))))
    return head + b''.join(sectors) + struct.pack('<%dI' % len(fat), *fat)

# ---------- the template ----------
DOCUMENT = '''Attribute VB_Name = "ThisDocument"
Attribute VB_Base = "0{00020906-0000-0000-C000-000000000046}"
Attribute VB_GlobalNameSpace = False
Attribute VB_Creatable = False
Attribute VB_PredeclaredId = True
Attribute VB_Exposed = True
Attribute VB_TemplateDerived = False
Attribute VB_Customizable = True
'''
CLASS_BASE = 'Attribute VB_Base = "0{FCFB3D2A-A0FA-1068-A738-08002B3371B5}"\n'

UI = XML + '''<customUI xmlns="http://schemas.microsoft.com/office/2006/01/customui" onLoad="BS_Load"><ribbon><tabs>
<tab id="bsTab" label="BondSmith"><group id="bsSpectra" label="Spectra">
<button id="bsEdit" label="Edit spectrum" size="large" imageMso="ChartEditDataSource" onAction="BS_Edit" screentip="Open the selected spectrum picture in BondSmith (or double-click it)"/>
<button id="bsUpdate" label="Update" size="large" imageMso="Refresh" onAction="BS_Update" screentip="Take the picture that BondSmith sent. It comes by itself when macOS lets BondSmith control Word."/>
</group></tab></tabs></ribbon></customUI>'''

def source(name):
    text = open(os.path.join(HERE, name), encoding='ascii').read().replace('\r\n', '\n')
    return text

def build(out):
    bas = source('BondSmithWord.bas')
    cls = source('BondSmithEvents.cls')
    cls = cls[cls.index('Attribute VB_Name'):]  # the lines before it exist only in an exported file
    first, rest = cls.split('\n', 1)
    exposed = 'Attribute VB_Exposed = False\n'
    cls = first + '\n' + CLASS_BASE + rest.replace(exposed, exposed + 'Attribute VB_TemplateDerived = False\nAttribute VB_Customizable = False\n')
    crlf = lambda t: t.replace('\n', '\r\n')
    vba = compound_file(project([('ThisDocument', 'Document', crlf(DOCUMENT)), ('BondSmithWord', 'Module', crlf(bas)),
                                 ('BondSmithEvents', 'Class', crlf(cls))]))
    rels = lambda *r: XML + '<Relationships xmlns="%s/relationships">%s</Relationships>' % (
        PKG, ''.join('<Relationship Id="rId%d" Type="%s" Target="%s"/>' % (i + 1, t, to) for i, (t, to) in enumerate(r)))
    parts = {
        '[Content_Types].xml': XML + '<Types xmlns="%s/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
            '<Default Extension="xml" ContentType="application/xml"/><Default Extension="bin" ContentType="application/vnd.ms-office.vbaProject"/>'
            '<Override PartName="/word/document.xml" ContentType="application/vnd.ms-word.template.macroEnabledTemplate.main+xml"/></Types>' % PKG,
        '_rels/.rels': rels((REL + '/officeDocument', 'word/document.xml'),
                            ('http://schemas.microsoft.com/office/2006/relationships/ui/extensibility', 'customUI/customUI.xml')),
        'word/document.xml': XML + '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>'
            'BondSmith tab for Word. This template lives in the Startup folder of Word.</w:t></w:r></w:p><w:sectPr/></w:body></w:document>',
        'word/_rels/document.xml.rels': rels(('http://schemas.microsoft.com/office/2006/relationships/vbaProject', 'vbaProject.bin')),
        'word/vbaProject.bin': vba,
        'customUI/customUI.xml': UI,
    }
    with zipfile.ZipFile(out, 'w', zipfile.ZIP_DEFLATED) as z:
        for name, data in parts.items():
            info = zipfile.ZipInfo(name, (2027, 1, 1, 0, 0, 0)); info.compress_type = zipfile.ZIP_DEFLATED
            z.writestr(info, data if isinstance(data, bytes) else data.encode('utf-8'))

if __name__ == '__main__':
    out = sys.argv[1] if len(sys.argv) > 1 else os.path.join(HERE, 'BondSmith.dotm')
    build(out)
    print('wrote', out)
