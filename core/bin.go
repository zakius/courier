package main

import (
	"encoding/binary"
	"errors"
	"fmt"
)

// encodeMessagesBin encodes a slice of messages (or an error) into a compact
// little-endian binary format for direct FFI transfer to the Rust UI.
//
// Wire layout:
//
//	u8 status (0 = ok, 1 = error)
//	if error: str(err.Error())
//	if ok:
//	  u32 count
//	  repeat count:
//	    str id, str otid, i64 threadKey, i64 sender,
//	    str senderName, str senderPic, str text, i64 ts, u8 e2ee,
//	    u8 hasReply [if 1: str id, i64 sender, str senderName, str text],
//	    u32 mediaLen [str kind, str mime, str name, i32 w, i32 h,
//	                  str title, str desc, str href, u8 hasUrl, u8 hasWa],
//	    u32 reactionsLen [i64 actor, str emoji],
//	    u32 mentionsLen [i64 id, u32 o, u32 l],
//	    u32 effectsLen [u32 o, u32 l, str emoji]
//
// where str is u32 byte length followed by UTF-8 bytes.
func encodeBinErr(err error) []byte {
	msg := err.Error()
	buf := make([]byte, 0, 5+len(msg))
	buf = append(buf, 1)
	return binPutStr(buf, msg)
}

// Fixed fields include the four-byte length of each string and list.
// Size the page before writing so long picture URLs don't force copies.
func messagesBinSize(ms []Message) int {
	n := 5
	for i := range ms {
		m := &ms[i]
		n += 62 + len(m.ID) + len(m.Otid) + len(m.SenderName) + len(m.SenderPic) + len(m.Text)
		if q := m.Reply; q != nil {
			n += 20 + len(q.ID) + len(q.SenderName) + len(q.Text)
		}
		for j := range m.Media {
			a := &m.Media[j]
			n += 34 + len(a.Kind) + len(a.Mime) + len(a.Name) + len(a.Title) + len(a.Desc) + len(a.Href)
		}
		for _, r := range m.Reactions {
			n += 12 + len(r.Emoji)
		}
		n += 16 * len(m.Mentions)
		for _, fx := range m.Effects {
			n += 12 + len(fx.Emoji)
		}
	}
	return n
}

func encodeMessagesBin(ms []Message, err error) []byte {
	if err != nil {
		return encodeBinErr(err)
	}
	buf := make([]byte, 0, messagesBinSize(ms))
	buf = append(buf, 0)
	buf = binary.LittleEndian.AppendUint32(buf, uint32(len(ms)))
	for i := range ms {
		m := &ms[i]
		buf = binPutStr(buf, m.ID)
		buf = binPutStr(buf, m.Otid)
		buf = binary.LittleEndian.AppendUint64(buf, uint64(m.ThreadKey))
		buf = binary.LittleEndian.AppendUint64(buf, uint64(m.Sender))
		buf = binPutStr(buf, m.SenderName)
		buf = binPutStr(buf, m.SenderPic)
		buf = binPutStr(buf, m.Text)
		buf = binary.LittleEndian.AppendUint64(buf, uint64(m.TS))
		buf = append(buf, boolByte(m.E2EE))
		if m.Reply != nil {
			buf = append(buf, 1)
			buf = binPutStr(buf, m.Reply.ID)
			buf = binary.LittleEndian.AppendUint64(buf, uint64(m.Reply.Sender))
			buf = binPutStr(buf, m.Reply.SenderName)
			buf = binPutStr(buf, m.Reply.Text)
		} else {
			buf = append(buf, 0)
		}
		buf = binary.LittleEndian.AppendUint32(buf, uint32(len(m.Media)))
		for j := range m.Media {
			a := &m.Media[j]
			buf = binPutStr(buf, a.Kind)
			buf = binPutStr(buf, a.Mime)
			buf = binPutStr(buf, a.Name)
			buf = binary.LittleEndian.AppendUint32(buf, uint32(int32(a.W)))
			buf = binary.LittleEndian.AppendUint32(buf, uint32(int32(a.H)))
			buf = binPutStr(buf, a.Title)
			buf = binPutStr(buf, a.Desc)
			buf = binPutStr(buf, a.Href)
			buf = append(buf, boolByte(a.URL != ""), boolByte(len(a.WA) > 0))
		}
		buf = binary.LittleEndian.AppendUint32(buf, uint32(len(m.Reactions)))
		for j := range m.Reactions {
			r := &m.Reactions[j]
			buf = binary.LittleEndian.AppendUint64(buf, uint64(r.Actor))
			buf = binPutStr(buf, r.Emoji)
		}
		buf = binary.LittleEndian.AppendUint32(buf, uint32(len(m.Mentions)))
		for j := range m.Mentions {
			mn := &m.Mentions[j]
			buf = binary.LittleEndian.AppendUint64(buf, uint64(mn.ID))
			buf = binary.LittleEndian.AppendUint32(buf, uint32(mn.Offset))
			buf = binary.LittleEndian.AppendUint32(buf, uint32(mn.Length))
		}
		buf = binary.LittleEndian.AppendUint32(buf, uint32(len(m.Effects)))
		for j := range m.Effects {
			fx := &m.Effects[j]
			buf = binary.LittleEndian.AppendUint32(buf, uint32(fx.Offset))
			buf = binary.LittleEndian.AppendUint32(buf, uint32(fx.Length))
			buf = binPutStr(buf, fx.Emoji)
		}
	}
	return buf
}

func threadsBinSize(ts []Thread) int {
	n := 5
	for i := range ts {
		t := &ts[i]
		n += 60 + len(t.Name) + len(t.Snippet) + len(t.Picture) + len(t.Emoji)
		for _, name := range t.Members {
			n += 4 + len(name)
		}
		for _, pic := range t.MemberPics {
			n += 4 + len(pic)
		}
		for _, r := range t.Readers {
			n += 24 + len(r.Name) + len(r.Picture)
		}
	}
	return n
}

// encodeThreadsBin encodes a slice of threads (or an error) into a compact
// little-endian binary format for direct FFI transfer to the Rust UI.
//
// Wire layout:
//
//	u8 status (0 = ok, 1 = error)
//	if error: str(err.Error())
//	if ok:
//	  u32 count
//	  repeat count:
//	    i64 key, str name, i64 type, str snippet,
//	    i64 lastActivity, i64 lastRead, str picture, str emoji,
//	    u32 membersLen [str member],
//	    u32 memberPicsLen [str pic],
//	    u32 readersLen [i64 id, str name, str picture, i64 ts]
//
// where str is u32 byte length followed by UTF-8 bytes.
func encodeThreadsBin(ts []Thread, err error) []byte {
	if err != nil {
		return encodeBinErr(err)
	}
	buf := make([]byte, 0, threadsBinSize(ts))
	buf = append(buf, 0)
	buf = binary.LittleEndian.AppendUint32(buf, uint32(len(ts)))
	for i := range ts {
		t := &ts[i]
		buf = binary.LittleEndian.AppendUint64(buf, uint64(t.Key))
		buf = binPutStr(buf, t.Name)
		buf = binary.LittleEndian.AppendUint64(buf, uint64(t.Type))
		buf = binPutStr(buf, t.Snippet)
		buf = binary.LittleEndian.AppendUint64(buf, uint64(t.LastActivity))
		buf = binary.LittleEndian.AppendUint64(buf, uint64(t.LastRead))
		buf = binPutStr(buf, t.Picture)
		buf = binPutStr(buf, t.Emoji)
		buf = binary.LittleEndian.AppendUint32(buf, uint32(len(t.Members)))
		for _, m := range t.Members {
			buf = binPutStr(buf, m)
		}
		buf = binary.LittleEndian.AppendUint32(buf, uint32(len(t.MemberPics)))
		for _, p := range t.MemberPics {
			buf = binPutStr(buf, p)
		}
		buf = binary.LittleEndian.AppendUint32(buf, uint32(len(t.Readers)))
		for j := range t.Readers {
			rd := &t.Readers[j]
			buf = binary.LittleEndian.AppendUint64(buf, uint64(rd.ID))
			buf = binPutStr(buf, rd.Name)
			buf = binPutStr(buf, rd.Picture)
			buf = binary.LittleEndian.AppendUint64(buf, uint64(rd.TS))
		}
	}
	return buf
}

// decodeThreadsBin decodes the binary format produced by encodeThreadsBin.
// Used by Go roundtrip tests to verify the wire encoding.
func decodeThreadsBin(buf []byte) ([]Thread, error) {
	r := binReader{buf: buf}
	status, err := r.u8()
	if err != nil {
		return nil, err
	}
	if status != 0 {
		msg, err := r.str()
		if err != nil {
			return nil, err
		}
		return nil, errors.New(msg)
	}
	n, err := r.u32()
	if err != nil {
		return nil, err
	}
	out := make([]Thread, n)
	for i := range out {
		t := &out[i]
		if t.Key, err = r.i64(); err != nil {
			return nil, err
		}
		if t.Name, err = r.str(); err != nil {
			return nil, err
		}
		if t.Type, err = r.i64(); err != nil {
			return nil, err
		}
		if t.Snippet, err = r.str(); err != nil {
			return nil, err
		}
		if t.LastActivity, err = r.i64(); err != nil {
			return nil, err
		}
		if t.LastRead, err = r.i64(); err != nil {
			return nil, err
		}
		if t.Picture, err = r.str(); err != nil {
			return nil, err
		}
		if t.Emoji, err = r.str(); err != nil {
			return nil, err
		}
		mlen, err := r.u32()
		if err != nil {
			return nil, err
		}
		if mlen > 0 {
			t.Members = make([]string, mlen)
			for j := range t.Members {
				if t.Members[j], err = r.str(); err != nil {
					return nil, err
				}
			}
		}
		plen, err := r.u32()
		if err != nil {
			return nil, err
		}
		if plen > 0 {
			t.MemberPics = make([]string, plen)
			for j := range t.MemberPics {
				if t.MemberPics[j], err = r.str(); err != nil {
					return nil, err
				}
			}
		}
		rlen, err := r.u32()
		if err != nil {
			return nil, err
		}
		if rlen > 0 {
			t.Readers = make([]Reader, rlen)
			for j := range t.Readers {
				if t.Readers[j].ID, err = r.i64(); err != nil {
					return nil, err
				}
				if t.Readers[j].Name, err = r.str(); err != nil {
					return nil, err
				}
				if t.Readers[j].Picture, err = r.str(); err != nil {
					return nil, err
				}
				if t.Readers[j].TS, err = r.i64(); err != nil {
					return nil, err
				}
			}
		}
	}
	if r.pos != len(r.buf) {
		return nil, fmt.Errorf("trailing %d bytes", len(r.buf)-r.pos)
	}
	return out, nil
}

func binPutStr(buf []byte, s string) []byte {
	buf = binary.LittleEndian.AppendUint32(buf, uint32(len(s)))
	return append(buf, s...)
}

func boolByte(b bool) byte {
	if b {
		return 1
	}
	return 0
}

// decodeMessagesBin decodes the binary format produced by encodeMessagesBin.
// Used by Go roundtrip tests to verify the wire encoding.
func decodeMessagesBin(buf []byte) ([]Message, error) {
	r := binReader{buf: buf}
	status, err := r.u8()
	if err != nil {
		return nil, err
	}
	if status != 0 {
		msg, err := r.str()
		if err != nil {
			return nil, err
		}
		return nil, errors.New(msg)
	}
	n, err := r.u32()
	if err != nil {
		return nil, err
	}
	out := make([]Message, n)
	for i := range out {
		m := &out[i]
		if m.ID, err = r.str(); err != nil {
			return nil, err
		}
		if m.Otid, err = r.str(); err != nil {
			return nil, err
		}
		if m.ThreadKey, err = r.i64(); err != nil {
			return nil, err
		}
		if m.Sender, err = r.i64(); err != nil {
			return nil, err
		}
		if m.SenderName, err = r.str(); err != nil {
			return nil, err
		}
		if m.SenderPic, err = r.str(); err != nil {
			return nil, err
		}
		if m.Text, err = r.str(); err != nil {
			return nil, err
		}
		if m.TS, err = r.i64(); err != nil {
			return nil, err
		}
		e2ee, err := r.u8()
		if err != nil {
			return nil, err
		}
		m.E2EE = e2ee != 0
		hasReply, err := r.u8()
		if err != nil {
			return nil, err
		}
		if hasReply != 0 {
			var q ReplyPreview
			if q.ID, err = r.str(); err != nil {
				return nil, err
			}
			if q.Sender, err = r.i64(); err != nil {
				return nil, err
			}
			if q.SenderName, err = r.str(); err != nil {
				return nil, err
			}
			if q.Text, err = r.str(); err != nil {
				return nil, err
			}
			m.Reply = &q
		}
		mlen, err := r.u32()
		if err != nil {
			return nil, err
		}
		m.Media = make([]Media, mlen)
		for j := range m.Media {
			a := &m.Media[j]
			if a.Kind, err = r.str(); err != nil {
				return nil, err
			}
			if a.Mime, err = r.str(); err != nil {
				return nil, err
			}
			if a.Name, err = r.str(); err != nil {
				return nil, err
			}
			w, err := r.i32()
			if err != nil {
				return nil, err
			}
			h, err := r.i32()
			if err != nil {
				return nil, err
			}
			a.W, a.H = int(w), int(h)
			if a.Title, err = r.str(); err != nil {
				return nil, err
			}
			if a.Desc, err = r.str(); err != nil {
				return nil, err
			}
			if a.Href, err = r.str(); err != nil {
				return nil, err
			}
			hasURL, err := r.u8()
			if err != nil {
				return nil, err
			}
			hasWA, err := r.u8()
			if err != nil {
				return nil, err
			}
			if hasURL != 0 {
				a.URL = "1"
			}
			if hasWA != 0 {
				a.WA = []byte{1}
			}
		}
		rlen, err := r.u32()
		if err != nil {
			return nil, err
		}
		m.Reactions = make([]Reaction, rlen)
		for j := range m.Reactions {
			if m.Reactions[j].Actor, err = r.i64(); err != nil {
				return nil, err
			}
			if m.Reactions[j].Emoji, err = r.str(); err != nil {
				return nil, err
			}
		}
		mnlen, err := r.u32()
		if err != nil {
			return nil, err
		}
		if mnlen > 0 {
			m.Mentions = make([]Mention, mnlen)
			for j := range m.Mentions {
				if m.Mentions[j].ID, err = r.i64(); err != nil {
					return nil, err
				}
				o, err := r.u32()
				if err != nil {
					return nil, err
				}
				l, err := r.u32()
				if err != nil {
					return nil, err
				}
				m.Mentions[j].Offset, m.Mentions[j].Length = int(o), int(l)
			}
		}
		fxlen, err := r.u32()
		if err != nil {
			return nil, err
		}
		if fxlen > 0 {
			m.Effects = make([]Effect, fxlen)
			for j := range m.Effects {
				o, err := r.u32()
				if err != nil {
					return nil, err
				}
				l, err := r.u32()
				if err != nil {
					return nil, err
				}
				emoji, err := r.str()
				if err != nil {
					return nil, err
				}
				m.Effects[j] = Effect{Offset: int(o), Length: int(l), Emoji: emoji}
			}
		}
	}
	if r.pos != len(r.buf) {
		return nil, fmt.Errorf("trailing %d bytes", len(r.buf)-r.pos)
	}
	return out, nil
}

type binReader struct {
	buf []byte
	pos int
}

func (r *binReader) u8() (byte, error) {
	if r.pos >= len(r.buf) {
		return 0, errors.New("unexpected EOF")
	}
	v := r.buf[r.pos]
	r.pos++
	return v, nil
}

func (r *binReader) u32() (uint32, error) {
	if r.pos+4 > len(r.buf) {
		return 0, errors.New("unexpected EOF")
	}
	v := binary.LittleEndian.Uint32(r.buf[r.pos : r.pos+4])
	r.pos += 4
	return v, nil
}

func (r *binReader) i32() (int32, error) {
	v, err := r.u32()
	return int32(v), err
}

func (r *binReader) i64() (int64, error) {
	if r.pos+8 > len(r.buf) {
		return 0, errors.New("unexpected EOF")
	}
	v := binary.LittleEndian.Uint64(r.buf[r.pos : r.pos+8])
	r.pos += 8
	return int64(v), nil
}

func (r *binReader) str() (string, error) {
	n, err := r.u32()
	if err != nil {
		return "", err
	}
	if uint64(r.pos)+uint64(n) > uint64(len(r.buf)) {
		return "", errors.New("unexpected EOF")
	}
	s := string(r.buf[r.pos : r.pos+int(n)])
	r.pos += int(n)
	return s, nil
}
