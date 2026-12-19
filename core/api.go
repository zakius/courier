package main

// The C API the GTK app links against. Requests and answers are JSON:
//
//	mgc_start(dir, offline, on_event) -> {"ok": {"me": "<id or empty>"}} | {"error": "..."}
//	mgc_call({"op": "threads", ...})  -> {"ok": <result>} | {"error": "..."}
//	mgc_free(answer)                     frees what mgc_start/mgc_call returned
//	mgc_stop()                           disconnects, saves the cookies, closes the db; no calls after it
//
// mgc_call blocks until the answer is ready, so the app calls it from worker
// threads only. Calls that need Meta wait up to 30 s for the connection while
// it's being made. on_event receives each Event as JSON on whichever Go thread
// produced it; the bytes are only valid during the call.

/*
#include <stdlib.h>
typedef void (*mgc_event_fn)(const char *json, size_t len);
static inline void mgc_call_event(mgc_event_fn f, const char *json, size_t len) { f(json, len); }
*/
import "C"

import (
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"os"
	"runtime/debug"
	"sync/atomic"
	"unsafe"
)

var (
	core       atomic.Pointer[Core] // the one started in this process
	errOffline = errors.New("offline mode")
)

// survive turns a panic in a call into its error answer, so one bug in a
// call doesn't take the whole app down.
func survive(out **C.char) {
	if r := recover(); r != nil {
		fmt.Fprintf(os.Stderr, "courier: panic: %v\n%s", r, debug.Stack())
		*out = answer(nil, fmt.Errorf("internal error: %v", r))
	}
}

//export mgc_start
func mgc_start(dataDir *C.char, offline C.int, onEvent C.mgc_event_fn) (out *C.char) {
	defer survive(&out)
	if core.Load() != nil {
		return answer(nil, fmt.Errorf("already started"))
	}
	emit := func(e Event) {
		b, err := json.Marshal(e)
		if err != nil {
			return
		}
		C.mgc_call_event(onEvent, (*C.char)(unsafe.Pointer(&b[0])), C.size_t(len(b)))
	}
	c, err := start(C.GoString(dataDir), offline != 0, emit)
	if err != nil {
		return answer(nil, err)
	}
	core.Store(c)
	return answer(connectResult{Me: idString(c.me.Load())}, nil)
}

//export mgc_call
func mgc_call(req *C.char) (out *C.char) {
	defer survive(&out)
	c := core.Load()
	if c == nil {
		return answer(nil, fmt.Errorf("not started"))
	}
	return answer(c.call([]byte(C.GoString(req))))
}

//export mgc_messages_bin
func mgc_messages_bin(threadKey C.longlong, before C.longlong, beforeID *C.char, limit C.int, outLen *C.size_t) (out *C.char) {
	defer surviveBin(&out, outLen)
	c := core.Load()
	if c == nil {
		return answerBinBytes(encodeBinErr(fmt.Errorf("not started")), outLen)
	}
	b := int64(before)
	if b == 0 {
		b = math.MaxInt64
	}
	lim := int(limit)
	if lim <= 0 {
		lim = 100
	}
	var bid string
	if beforeID != nil {
		bid = C.GoString(beforeID)
	}
	ms, err := c.store.messages(int64(threadKey), b, bid, lim, c.canFetchGap)
	return answerBinBytes(encodeMessagesBin(ms, err), outLen)
}

//export mgc_threads_bin
func mgc_threads_bin(outLen *C.size_t) (out *C.char) {
	defer surviveBin(&out, outLen)
	c := core.Load()
	if c == nil {
		return answerBinBytes(encodeBinErr(fmt.Errorf("not started")), outLen)
	}
	ts, err := c.store.threads()
	return answerBinBytes(encodeThreadsBin(ts, err), outLen)
}

func surviveBin(out **C.char, outLen *C.size_t) {
	if r := recover(); r != nil {
		fmt.Fprintf(os.Stderr, "courier: panic: %v\n%s", r, debug.Stack())
		*out = answerBinBytes(encodeBinErr(fmt.Errorf("internal error: %v", r)), outLen)
	}
}

func answerBinBytes(buf []byte, outLen *C.size_t) *C.char {
	*outLen = C.size_t(len(buf))
	return (*C.char)(C.CBytes(buf))
}

//export mgc_free
func mgc_free(p *C.char) {
	C.free(unsafe.Pointer(p))
}

//export mgc_stop
func mgc_stop() {
	if c := core.Load(); c != nil {
		c.shutdown()
	}
}

func answer(v any, err error) *C.char {
	var b []byte
	if err != nil {
		b, _ = json.Marshal(map[string]string{"error": err.Error()})
	} else if b, err = json.Marshal(map[string]any{"ok": v}); err != nil {
		b, _ = json.Marshal(map[string]string{"error": err.Error()})
	}
	return C.CString(string(b))
}

func idString(id int64) string {
	if id == 0 {
		return ""
	}
	return fmt.Sprint(id)
}

// request holds the arguments of every op; each uses the fields it needs.
type request struct {
	Op       string            `json:"op"`
	Thread   int64             `json:"thread,string"`
	Seq      uint64            `json:"seq"`
	Through  int64             `json:"through"`
	Before   int64             `json:"before"`
	BeforeID string            `json:"beforeId"`
	Limit    int               `json:"limit"`
	Msg      string            `json:"msg"`
	I        int               `json:"i"`
	Emoji    string            `json:"emoji"`
	PIN      string            `json:"pin"`
	URL      string            `json:"url"`
	Video    bool              `json:"video"`
	Cookies  map[string]string `json:"cookies"`
	Send     sendRequest       `json:"send"`
	Keys     []string          `json:"keys"` // chat keys, for the setPins and setNoBackfill lists
}

type ok struct {
	OK bool `json:"ok"`
}

func (c *Core) call(raw []byte) (any, error) {
	var r request
	if err := json.Unmarshal(raw, &r); err != nil {
		return nil, err
	}
	// what the database answers, or the media cache
	switch r.Op {
	case "connect":
		return c.connect()
	case "login":
		return c.login(r.Cookies)
	case "threads":
		return c.store.threads()
	case "messages":
		before := r.Before
		if before == 0 {
			before = math.MaxInt64
		}
		lim := r.Limit
		if lim <= 0 {
			lim = 100
		}
		return c.store.messages(r.Thread, before, r.BeforeID, lim, c.canFetchGap)
	case "pins":
		return c.store.keyList(pinsKey)
	case "setPins":
		return c.store.setKeyList(pinsKey, r.Keys)
	case "noBackfill":
		return c.store.keyList(noBackfillKey)
	case "setNoBackfill":
		return c.store.setKeyList(noBackfillKey, r.Keys)
	case "effects":
		return c.store.effectWords(r.Thread)
	case "members":
		return c.store.members(r.Thread)
	case "history":
		return map[string]string{"status": c.historyStatus()}, nil
	case "media":
		path, err := c.mediaFile(r.Msg, r.I)
		return map[string]string{"path": path}, err
	case "picture":
		path, err := c.picture(r.URL)
		return map[string]string{"path": path}, err
	case "web":
		path, err := c.webFile(r.URL, r.Video)
		return map[string]string{"path": path}, err
	case "embed":
		return c.embed(r.URL)
	case "refresh":
		c.openChat(r.Thread, r.Seq)
		if r.Thread == 0 || c.offline {
			return ok{true}, nil
		}
		// a chat opened while connecting catches up once connected
		if err := c.needOnline(); err != nil {
			return nil, err
		}
		c.wakeWorker()
		return ok{true}, nil
	}
	// the rest goes to Meta
	if err := c.needOnline(); err != nil {
		return nil, err
	}
	switch r.Op {
	case "send":
		s := r.Send
		if err := s.check(); err != nil {
			return nil, err
		}
		if c.store.threadType(s.Thread) == 0 {
			return nil, fmt.Errorf("unknown thread")
		}
		files, err := readUploads(s.Files)
		if err != nil {
			return nil, err
		}
		return ok{true}, c.send(c.ctx, s.Thread, s.Text, s.ReplyTo, s.Otid, s.Mentions, s.Effects, files)
	case "read":
		return ok{true}, c.markRead(c.ctx, r.Thread, r.Through)
	case "older":
		more, async, err := c.fetchOlder(c.ctx, r.Thread, r.Before, r.BeforeID)
		if err != nil {
			c.log.Warn().Err(err).Int64("thread", r.Thread).Msg("fetching history")
		}
		return map[string]bool{"more": more, "async": async}, err
	case "react":
		if r.Msg == "" {
			return nil, fmt.Errorf("no message")
		}
		return ok{true}, c.sendReaction(c.ctx, r.Msg, r.Emoji)
	case "pin":
		err := c.restorePIN(c.ctx, r.PIN)
		if err != nil {
			c.log.Warn().Err(err).Msg("PIN restore failed")
		}
		return ok{true}, err
	}
	return nil, fmt.Errorf("unknown op %q", r.Op)
}
