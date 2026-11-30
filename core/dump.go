package main

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"sync/atomic"
	"time"

	"google.golang.org/protobuf/encoding/protojson"
	"google.golang.org/protobuf/proto"
)

// MGC_DUMP=<dir> writes every Lightspeed table we receive to <dir> as JSON,
// for working out what Meta actually sends. It holds message contents, so
// it's off unless asked for.
var dumpDir = os.Getenv("MGC_DUMP")
var dumpSeq atomic.Int64

// dumpProtos writes decoded E2EE payloads (protobufs) the same way.
func dumpProtos(label string, msgs ...proto.Message) {
	if dumpDir == "" {
		return
	}
	out := map[string]any{"label": label}
	for i, m := range msgs {
		if m == nil {
			continue
		}
		if raw, err := protojson.Marshal(m); err == nil {
			out[fmt.Sprintf("%d:%T", i, m)] = json.RawMessage(raw)
		}
	}
	dumpAny(out)
}

func dumpAny(v any) {
	if dumpDir == "" {
		return
	}
	raw, err := json.MarshalIndent(v, "", " ")
	if err != nil {
		return
	}
	name := fmt.Sprintf("%s-%04d.json", time.Now().Format("150405"), dumpSeq.Add(1))
	os.WriteFile(filepath.Join(dumpDir, name), raw, 0o600)
}
