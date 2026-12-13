package main

import (
	"math"
	"reflect"
	"testing"

	"go.mau.fi/mautrix-meta/pkg/messagix/table"
)

func TestMentions(t *testing.T) {
	names := map[int64]string{123: "Anna", 45: "Żółw 🐢"}
	name := func(id int64) string { return names[id] }

	text, ms := resolveWAMentions("hi @123@msgr and @45, not @1234", []string{"123@msgr", "45@msgr"}, name)
	if text != "hi @Anna and @Żółw 🐢, not @1234" {
		t.Fatalf("text %q", text)
	}
	// UTF-16 offsets: the turtle is two code units
	if want := []Mention{{123, 3, 5}, {45, 13, 8}}; !reflect.DeepEqual(ms, want) {
		t.Fatalf("mentions %v, want %v", ms, want)
	}
	if !validMentions(text, ms) || validMentions(text, []Mention{{1, 30, 5}}) || validMentions(text, []Mention{{1, 3, 5}, {2, 5, 2}}) {
		t.Fatal("validMentions")
	}

	wire, jids := waMentionText(text, ms)
	if wire != "hi @123@msgr and @45@msgr, not @1234" || !reflect.DeepEqual(jids, []string{"123@msgr", "45@msgr"}) {
		t.Fatalf("wire %q %v", wire, jids)
	}
	if back, _ := resolveWAMentions(wire, jids, name); back != text {
		t.Fatalf("round trip %q", back)
	}
}

func TestLSThreadEmoji(t *testing.T) {
	shifted := &table.LSUpdateOrInsertThread{CustomEmojiImageUrl: "🐣"}
	fixed := &table.LSUpdateOrInsertThread{CustomEmoji: "🐣", CustomEmojiImageUrl: "https://static.xx.fbcdn.net/images/emoji.php/v9/t43/1/72/1f423.png"}
	if lsThreadEmoji(shifted) != "🐣" || lsThreadEmoji(fixed) != "🐣" || lsThreadEmoji(&table.LSUpdateOrInsertThread{}) != "" {
		t.Fatal("quick reaction emoji")
	}
}

func TestWordEffects(t *testing.T) {
	fx := wordEffects(`{"word_effects":{"magic_word_lengths":[5,9],"magic_word_offsets":[0,6],"magic_word_emojis":["😻","🥸"]}}`)
	if want := []Effect{{0, 5, "😻"}, {6, 9, "🥸"}}; !reflect.DeepEqual(fx, want) {
		t.Fatalf("effects %v", fx)
	}
	if wordEffects("") != nil || wordEffects("{}") != nil {
		t.Fatal("empty dataclass")
	}
	// what we send reads back the same, and no effects sends no blob
	if back := wordEffects(*wordEffectsData(fx)); !reflect.DeepEqual(back, fx) {
		t.Fatalf("round trip %v", back)
	}
	if wordEffectsData(nil) != nil {
		t.Fatal("blob without effects")
	}
	// a mention before the word moves it
	wire := "@45@msgr HELLO"
	text, _ := resolveWAMentions(wire, []string{"45@msgr"}, func(int64) string { return "Żółw 🐢" })
	got := shiftEffects(wire, text, []Effect{{9, 5, "😻"}})
	if len(got) != 1 || text[len(text)-5:] != "HELLO" || got[0].Offset != utf16Len(text)-5 {
		t.Fatalf("shifted %v in %q", got, text)
	}
}

func TestInvalidSpanLengths(t *testing.T) {
	for _, length := range []int{-1, 0, math.MaxInt} {
		fx := []Effect{{Offset: 1, Length: length, Emoji: "🎉"}}
		if validEffects("hi", fx) || validMentions("hi", []Mention{{ID: 1, Offset: 1, Length: length}}) {
			t.Fatalf("accepted length %d", length)
		}
		if shifted := shiftEffects("hi", "hello", fx); len(shifted) != 0 {
			t.Fatalf("shifted invalid effect: %v", shifted)
		}
	}
}
