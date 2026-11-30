package main

import (
	"encoding/json"
	"testing"

	"go.mau.fi/mautrix-meta/pkg/messagix/lightspeed"
	"go.mau.fi/mautrix-meta/pkg/messagix/table"
)

// The step Meta sends when a chat with an E2EE side is read on another device.
func TestReceiveMarkThreadReadNative(t *testing.T) {
	var steps any
	json.Unmarshal([]byte(`[5,"receiveMarkThreadReadNative",[19,"1000000000000001"],[19,"1700000000000"]]`), &steps)
	tbl := &table.LSTable{}
	lightspeed.NewLightSpeedDecoder(table.SPToDepMap([]string{"receiveMarkThreadReadNative"}), tbl).Decode(steps)
	if len(tbl.LSMarkThreadReadV2) != 1 {
		t.Fatal("not decoded")
	}
	if r := tbl.LSMarkThreadReadV2[0]; r.ThreadKey != 1000000000000001 || r.LastReadWatermarkTimestampMs != 1700000000000 {
		t.Fatalf("%+v", r)
	}
}
