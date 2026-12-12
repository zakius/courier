package main

import (
	"encoding/json"
	"fmt"
	"net/url"
	"slices"
	"strconv"
	"strings"
	"unicode/utf16"
	"unicode/utf8"

	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/armadilloutil"
	"go.mau.fi/whatsmeow/proto/waArmadilloApplication"
	"go.mau.fi/whatsmeow/proto/waArmadilloXMA"
	"go.mau.fi/whatsmeow/proto/waConsumerApplication"
	"go.mau.fi/whatsmeow/proto/waMediaTransport"
	"go.mau.fi/whatsmeow/proto/waMsgApplication"
	"google.golang.org/protobuf/proto"

	"go.mau.fi/mautrix-meta/pkg/messagix/socket"
	"go.mau.fi/mautrix-meta/pkg/messagix/table"
)

// waContent is what one E2EE ConsumerApplication payload means for us:
// a message body, or a change to an earlier message.
type waContent struct {
	Text     string
	Mentions []string // JIDs tagged in Text, which holds "@<jid>" placeholders for them
	Effects  []Effect
	Media    []Media
	ReplyTo  string // quoted message id

	ReactTo, Reaction string // Reaction == "" with ReactTo set removes it
	EditOf, EditText  string
	Unsend            string
	Skip              bool // receipts, key distribution and other non-content
}

// waConvert decodes a payload. paths maps media object ids to fresh download
// paths; the encrypted archive serves media from different paths than live
// messages do.
func waConvert(ca *waConsumerApplication.ConsumerApplication, meta *waMsgApplication.MessageApplication_Metadata, paths map[string]string) (out waContent) {
	out.ReplyTo = meta.GetQuotedMessage().GetStanzaID()
	out.Effects = wordEffects(meta.GetReadonlyMetadataDataclass())
	if revoke := ca.GetPayload().GetApplicationData().GetRevoke(); revoke != nil {
		out.Unsend = revoke.GetKey().GetID()
		return
	}
	content := ca.GetPayload().GetContent()
	media := func(tr *waMediaTransport.WAMediaTransport, kind string, mt whatsmeow.MediaType, err error) *Media {
		if err != nil || tr == nil {
			out.Text = fmt.Sprintf("[%s that couldn't be decoded]", kind)
			return nil
		}
		out.Media = append(out.Media, waMedia(tr, kind, mt, paths))
		return &out.Media[len(out.Media)-1]
	}
	image := func(msg *waConsumerApplication.ConsumerApplication_ImageMessage) {
		out.Text, out.Mentions = msg.GetCaption().GetText(), msg.GetCaption().GetMentionedJID()
		t, err := msg.Decode()
		if m := media(t.GetIntegral().GetTransport(), "image", whatsmeow.MediaImage, err); m != nil {
			m.W, m.H = int(t.GetAncillary().GetWidth()), int(t.GetAncillary().GetHeight())
		}
	}
	video := func(msg *waConsumerApplication.ConsumerApplication_VideoMessage) {
		out.Text, out.Mentions = msg.GetCaption().GetText(), msg.GetCaption().GetMentionedJID()
		t, err := msg.Decode()
		if m := media(t.GetIntegral().GetTransport(), "video", whatsmeow.MediaVideo, err); m != nil {
			m.W, m.H = int(t.GetAncillary().GetWidth()), int(t.GetAncillary().GetHeight())
		}
	}
	switch c := content.GetContent().(type) {
	case nil:
		out.Skip = true
	case *waConsumerApplication.ConsumerApplication_Content_MessageText:
		out.Text, out.Mentions = c.MessageText.GetText(), c.MessageText.GetMentionedJID()
	case *waConsumerApplication.ConsumerApplication_Content_ExtendedTextMessage:
		x := c.ExtendedTextMessage
		out.Text, out.Mentions = x.GetText().GetText(), x.GetText().GetMentionedJID()
		if x.GetTitle() != "" || x.GetCanonicalURL() != "" {
			link := Media{Kind: "link", Title: x.GetTitle(), Desc: x.GetDescription(), Href: x.GetCanonicalURL()}
			if link.Href == "" {
				link.Href = x.GetMatchedText()
			}
			if t, err := x.DecodeThumbnail(); err == nil && t.GetIntegral().GetTransport().GetIntegral().GetDirectPath() != "" {
				tr := t.GetIntegral().GetTransport()
				link.WA, _ = proto.Marshal(tr)
				link.WAType, link.Mime = string(whatsmeow.MediaImage), tr.GetAncillary().GetMimetype()
				link.W, link.H = int(t.GetAncillary().GetWidth()), int(t.GetAncillary().GetHeight())
			}
			out.Media = append(out.Media, link)
		}
	case *waConsumerApplication.ConsumerApplication_Content_ImageMessage:
		image(c.ImageMessage)
	case *waConsumerApplication.ConsumerApplication_Content_VideoMessage:
		video(c.VideoMessage)
	case *waConsumerApplication.ConsumerApplication_Content_ViewOnceMessage:
		switch v := c.ViewOnceMessage.GetViewOnceContent().(type) {
		case *waConsumerApplication.ConsumerApplication_ViewOnceMessage_ImageMessage:
			image(v.ImageMessage)
		case *waConsumerApplication.ConsumerApplication_ViewOnceMessage_VideoMessage:
			video(v.VideoMessage)
		}
	case *waConsumerApplication.ConsumerApplication_Content_StickerMessage:
		t, err := c.StickerMessage.Decode()
		if id := t.GetAncillary().GetReceiverFetchID(); id != "" {
			out.Media = append(out.Media, Media{Kind: "sticker", ReceiverFetch: id})
		} else {
			media(t.GetIntegral().GetTransport(), "sticker", whatsmeow.MediaImage, err)
		}
	case *waConsumerApplication.ConsumerApplication_Content_AudioMessage:
		t, err := c.AudioMessage.Decode()
		media(t.GetIntegral().GetTransport(), "audio", whatsmeow.MediaAudio, err)
	case *waConsumerApplication.ConsumerApplication_Content_DocumentMessage:
		t, err := c.DocumentMessage.Decode()
		if m := media(t.GetIntegral().GetTransport(), "file", whatsmeow.MediaDocument, err); m != nil {
			m.Name = c.DocumentMessage.GetFileName()
		}
	case *waConsumerApplication.ConsumerApplication_Content_ReactionMessage:
		out.ReactTo, out.Reaction = c.ReactionMessage.GetKey().GetID(), c.ReactionMessage.GetText()
	case *waConsumerApplication.ConsumerApplication_Content_EditMessage:
		out.EditOf, out.EditText, out.Mentions = c.EditMessage.GetKey().GetID(), c.EditMessage.GetMessage().GetText(), c.EditMessage.GetMessage().GetMentionedJID()
	default:
		// known limit: polls, locations, contacts etc. show as their type name
		kind := fmt.Sprintf("%T", c)
		out.Text = "[" + strings.TrimPrefix(kind[strings.LastIndex(kind, "_")+1:], "Content") + "]"
	}
	return
}

// lsMedia converts a Lightspeed attachment row; blob and legacy attachments
// share these fields.
func lsMedia(typ table.AttachmentType, playURL, playMime, mime, prevURL, prevMime, name string, w, h int64) Media {
	m := Media{Name: name, URL: playURL, Mime: playMime, W: int(w), H: int(h)}
	if m.Mime == "" {
		m.Mime = mime
	}
	if m.URL == "" {
		m.URL, m.Mime = prevURL, prevMime
	}
	switch typ {
	case table.AttachmentTypeImage, table.AttachmentTypeAnimatedImage, table.AttachmentTypeEphemeralImage:
		m.Kind = "image"
	case table.AttachmentTypeVideo, table.AttachmentTypeEphemeralVideo:
		m.Kind = "video"
	case table.AttachmentTypeAudio, table.AttachmentTypeSoundBite:
		m.Kind = "audio"
	case table.AttachmentTypeSticker, table.AttachmentTypeSelfieSticker, table.AttachmentTypeThirdPartySticker:
		m.Kind = "sticker"
	default:
		m.Kind = "file"
	}
	return m
}

func lsMessage(m *table.WrappedMessage) (text string, media []Media, replyTo, replyText string) {
	replyTo, replyText = m.ReplySourceId, m.ReplyMessageText
	if replyText == "" {
		replyText = m.ReplySnippet
	}
	text = m.Text
	// Meta sometimes sends the same attachment row twice in one batch
	seen := map[string]bool{}
	dup := func(fbid string) bool {
		if fbid == "" {
			return false
		}
		defer func() { seen[fbid] = true }()
		return seen[fbid]
	}
	for _, a := range m.BlobAttachments {
		if dup(a.AttachmentFbid) {
			continue
		}
		media = append(media, lsMedia(a.AttachmentType, a.PlayableUrl, a.PlayableUrlMimeType, a.AttachmentMimeType, a.PreviewUrl, a.PreviewUrlMimeType, a.Filename, a.PreviewWidth, a.PreviewHeight))
	}
	for _, a := range m.Attachments {
		if dup(a.AttachmentFbid) {
			continue
		}
		media = append(media, lsMedia(a.AttachmentType, a.PlayableUrl, a.PlayableUrlMimeType, a.AttachmentMimeType, a.PreviewUrl, a.PreviewUrlMimeType, a.Filename, a.PreviewWidth, a.PreviewHeight))
	}
	for _, s := range m.Stickers {
		if dup(s.AttachmentFbid) {
			continue
		}
		media = append(media, Media{Kind: "sticker", URL: s.PreviewUrl, Mime: s.PreviewUrlMimeType, W: int(s.PreviewWidth), H: int(s.PreviewHeight)})
	}
	for _, x := range m.XMAAttachments {
		if dup(x.AttachmentFbid) {
			continue
		}
		// link previews and shares, rendered as a card
		href := x.ActionUrl
		if x.CTA != nil && x.CTA.ActionUrl != "" {
			href = x.CTA.ActionUrl
		}
		desc := x.SubtitleText
		if desc == "" {
			desc = x.DescriptionText
		}
		if x.TitleText == "" && href == "" {
			if text == "" {
				text = "[shared content]"
			}
			continue
		}
		media = append(media, Media{Kind: "link", Title: x.TitleText, Desc: desc, Href: unwrapFBRedirect(href),
			URL: x.PreviewUrl, Mime: x.PreviewUrlMimeType, W: int(x.PreviewWidth), H: int(x.PreviewHeight)})
	}
	return
}

// unwrapFBRedirect turns l.facebook.com/l.php?u=<target> into the target, so
// links go straight to the site instead of through Meta's click tracking.
func unwrapFBRedirect(addr string) string {
	if u, err := url.Parse(addr); err == nil && u.Path == "/l.php" {
		if target := u.Query().Get("u"); target != "" {
			return target
		}
	}
	return addr
}

// waConvertSub decodes either kind of E2EE application payload Messenger
// uses: ConsumerApplication (text, media, reactions...) or Armadillo (link
// shares, galleries, view-once, story replies...).
func waConvertSub(sub any, meta *waMsgApplication.MessageApplication_Metadata, paths map[string]string) waContent {
	if pm, ok := sub.(proto.Message); ok {
		dumpProtos("e2ee", pm, meta)
	}
	switch s := sub.(type) {
	case *waConsumerApplication.ConsumerApplication:
		return waConvert(s, meta, paths)
	case *waArmadilloApplication.Armadillo:
		return armadilloConvert(s, meta, paths)
	}
	return waContent{Skip: true}
}

// waMedia stores an E2EE attachment's transport, pointed at the archive's
// download path when paths has one for it.
func waMedia(tr *waMediaTransport.WAMediaTransport, kind string, mt whatsmeow.MediaType, paths map[string]string) Media {
	if p := paths[tr.GetAncillary().GetObjectID()]; p != "" && tr.GetIntegral() != nil {
		tr = proto.CloneOf(tr)
		tr.Integral.DirectPath = proto.String(p)
	}
	wa, _ := proto.Marshal(tr)
	return Media{Kind: kind, Mime: tr.GetAncillary().GetMimetype(), WA: wa, WAType: string(mt)}
}

func armadilloConvert(arm *waArmadilloApplication.Armadillo, meta *waMsgApplication.MessageApplication_Metadata, paths map[string]string) (out waContent) {
	out.ReplyTo = meta.GetQuotedMessage().GetStanzaID()
	switch c := arm.GetPayload().GetContent().GetContent().(type) {
	case nil:
		out.Skip = true // signals and other non-content
	case *waArmadilloApplication.Armadillo_Content_ExtendedContentMessage:
		x := c.ExtendedContentMessage
		out.Text = x.GetMessageText()
		var link string
		for _, cta := range x.GetCtas() {
			for _, candidate := range []string{cta.GetNativeURL(), cta.GetActionURL()} {
				if u, err := url.Parse(candidate); err == nil && (u.Scheme == "https" || u.Scheme == "http") && u.Host != "" && link == "" {
					link = unwrapFBRedirect(candidate)
				}
				if strings.HasPrefix(candidate, "messenger://location_share") && out.Text == "" {
					out.Text = "📍 Shared a location"
				}
			}
		}
		if x.GetTargetType() == waArmadilloXMA.ExtendedContentMessage_FB_STORY_REPLY && out.Text != "" {
			out.Text = "↩ Replied to a story: " + out.Text
		}
		if link != "" || x.GetTitleText() != "" {
			card := Media{Kind: "link", Title: x.GetTitleText(), Desc: x.GetSubtitleText(), Href: link}
			for _, raw := range x.GetPreviews() {
				if img, err := armadilloutil.Unmarshal(&waMediaTransport.ImageTransport{}, raw, 2); err == nil {
					m := waMedia(img.GetIntegral().GetTransport(), "link", whatsmeow.MediaImage, paths)
					card.WA, card.WAType, card.Mime = m.WA, m.WAType, m.Mime
					card.W, card.H = int(img.GetAncillary().GetWidth()), int(img.GetAncillary().GetHeight())
					break
				}
			}
			out.Media = append(out.Media, card)
		}
		if out.Text == "" && len(out.Media) == 0 {
			out.Text = "[" + strings.ToLower(strings.ReplaceAll(x.GetTargetType().String(), "_", " ")) + ", open it in the Messenger app]"
		}
	case *waArmadilloApplication.Armadillo_Content_ImageGalleryMessage_:
		images, err := c.ImageGalleryMessage.Decode()
		if err != nil {
			out.Text = "[image gallery that couldn't be decoded]"
		}
		for _, img := range images {
			m := waMedia(img.GetIntegral().GetTransport(), "image", whatsmeow.MediaImage, paths)
			m.W, m.H = int(img.GetAncillary().GetWidth()), int(img.GetAncillary().GetHeight())
			out.Media = append(out.Media, m)
		}
	case *waArmadilloApplication.Armadillo_Content_RavenMessage_, *waArmadilloApplication.Armadillo_Content_RavenMessageMsgr:
		// known limit: view-once media isn't shown; honouring "once" needs viewed-state tracking
		out.Text = "[view-once photo or video, open it in the Messenger app]"
	case *waArmadilloApplication.Armadillo_Content_BumpExistingMessage_:
		out.Text = "Bumped a message"
		out.ReplyTo = c.BumpExistingMessage.GetKey().GetID()
	default:
		kind := fmt.Sprintf("%T", c)
		out.Text = "[" + kind[strings.LastIndex(kind, "_")+1:] + ", open it in the Messenger app]"
	}
	return
}

// lsThreadEmoji is a thread's quick reaction emoji. Meta's
// LSUpdateOrInsertThread has one column more than messagix knows, ahead of
// the emoji: the emoji lands in CustomEmojiImageUrl and its picture's URL in
// OutgoingBubbleColor. Should messagix catch up, the URL is back in
// CustomEmojiImageUrl and CustomEmoji holds the emoji again.
func lsThreadEmoji(th *table.LSUpdateOrInsertThread) string {
	if th.CustomEmojiImageUrl != "" && !strings.HasPrefix(th.CustomEmojiImageUrl, "http") {
		return th.CustomEmojiImageUrl
	}
	return th.CustomEmoji
}

// lsMentions reads a Lightspeed message's tags; the names are already in the text.
func lsMentions(m *table.WrappedMessage) []Mention {
	parsed, _ := (&socket.MentionData{MentionIDs: m.MentionIds, MentionOffsets: m.MentionOffsets,
		MentionLengths: m.MentionLengths, MentionTypes: m.MentionTypes}).Parse()
	var out []Mention
	for _, p := range parsed {
		if p.ID > 0 && p.Length > 0 { // hand-typed "@Name" comes as a zero-length placeholder of type "n"
			out = append(out, Mention{ID: p.ID, Offset: p.Offset, Length: p.Length})
		}
	}
	return out
}

func utf16Len(s string) int {
	n := 0
	for _, r := range s {
		n += utf16.RuneLen(r)
	}
	return n
}

// resolveWAMentions turns E2EE "@<jid>" placeholders into "@Name" and records
// where each one ended up. Both "@123@msgr" and WhatsApp's "@123" occur.
func resolveWAMentions(text string, jids []string, name func(id int64) string) (string, []Mention) {
	if len(jids) == 0 {
		return text, nil
	}
	var out strings.Builder
	var mentions []Mention
	units := 0 // UTF-16 length of out
	for i := 0; i < len(text); {
		matched := false
		if text[i] == '@' {
			for _, jid := range jids {
				user, _, _ := strings.Cut(jid, "@")
				id, err := strconv.ParseInt(user, 10, 64)
				if err != nil {
					continue
				}
				rest := text[i+1:]
				n := 0
				if strings.HasPrefix(rest, jid) {
					n = len(jid)
				} else if strings.HasPrefix(rest, user) && (len(rest) == len(user) || rest[len(user)] < '0' || rest[len(user)] > '9') {
					n = len(user)
				}
				if n == 0 {
					continue
				}
				label := name(id)
				if label == "" {
					label = user
				}
				tag := "@" + label
				length := utf16Len(tag)
				mentions = append(mentions, Mention{ID: id, Offset: units, Length: length})
				out.WriteString(tag)
				units += length
				i += 1 + n
				matched = true
				break
			}
		}
		if !matched {
			r, size := utf8.DecodeRuneInString(text[i:])
			out.WriteRune(r)
			units += utf16.RuneLen(r)
			i += size
		}
	}
	return out.String(), mentions
}

// waMentionText is the E2EE wire form of a message with tags: each tagged span
// becomes "@<jid>", and the JIDs are listed alongside.
func waMentionText(text string, mentions []Mention) (string, []string) {
	if len(mentions) == 0 {
		return text, nil
	}
	u := utf16.Encode([]rune(text))
	size := len(u)
	jids := make([]string, len(mentions))
	for i, m := range mentions {
		jids[i] = strconv.FormatInt(m.ID, 10) + "@msgr"
		size += 1 + len(jids[i]) - m.Length
	}
	out := make([]uint16, 0, size)
	prev := 0
	for i, m := range mentions {
		out = append(out, u[prev:m.Offset]...)
		out = append(out, '@')
		// A decimal ID followed by @msgr is ASCII.
		for _, r := range jids[i] {
			out = append(out, uint16(r))
		}

		prev = m.Offset + m.Length
	}
	out = append(out, u[prev:]...)
	return string(utf16.Decode(out)), jids
}

// validMentions checks client-supplied tags: in bounds, in order, not overlapping.
func validMentions(text string, mentions []Mention) bool {
	if len(mentions) == 0 {
		return true
	}
	n, prev := utf16Len(text), 0
	for _, m := range mentions {
		if m.ID <= 0 || m.Offset < prev || m.Length <= 0 || m.Offset > n-m.Length {
			return false
		}
		prev = m.Offset + m.Length
	}
	return true
}

// wordEffectsBlob is how a message's "word effects" (a word in the text that
// rains an emoji) ride in E2EE message metadata, as a JSON string:
// {"word_effects":{"magic_word_offsets":[0],"magic_word_lengths":[5],"magic_word_emojis":["😻"]}}
type wordEffectsBlob struct {
	WordEffects struct {
		Offsets []int    `json:"magic_word_offsets"`
		Lengths []int    `json:"magic_word_lengths"`
		Emojis  []string `json:"magic_word_emojis"`
	} `json:"word_effects"`
}

// wordEffects reads the word effects the sender's client attached.
func wordEffects(dataclass string) []Effect {
	if dataclass == "" {
		return nil
	}
	var d wordEffectsBlob
	if json.Unmarshal([]byte(dataclass), &d) != nil {
		return nil
	}
	w := d.WordEffects
	var out []Effect
	for i := range w.Offsets {
		if i < len(w.Lengths) && i < len(w.Emojis) && w.Lengths[i] > 0 && w.Emojis[i] != "" {
			out = append(out, Effect{Offset: w.Offsets[i], Length: w.Lengths[i], Emoji: w.Emojis[i]})
		}
	}
	return out
}

// wordEffectsData is the metadata blob for sending fx; nil for none.
func wordEffectsData(fx []Effect) *string {
	if len(fx) == 0 {
		return nil
	}
	var d wordEffectsBlob
	w := &d.WordEffects
	w.Offsets = make([]int, 0, len(fx))
	w.Lengths = make([]int, 0, len(fx))
	w.Emojis = make([]string, 0, len(fx))
	for _, e := range fx {
		w.Offsets = append(w.Offsets, e.Offset)
		w.Lengths = append(w.Lengths, e.Length)
		w.Emojis = append(w.Emojis, e.Emoji)
	}
	raw, _ := json.Marshal(d)
	return proto.String(string(raw))
}

// validEffects checks client-supplied word effects: in bounds, with an emoji.
func validEffects(text string, fx []Effect) bool {
	if len(fx) == 0 {
		return true
	}
	n := utf16Len(text)
	for _, e := range fx {
		if e.Offset < 0 || e.Length <= 0 || e.Offset > n-e.Length || e.Emoji == "" {
			return false
		}
	}
	return true
}

// shiftEffects re-finds effect words after mention placeholders were replaced
// with names, which moves everything after them.
func shiftEffects(wire, text string, fx []Effect) []Effect {
	if wire == text || len(fx) == 0 {
		return fx
	}
	wu, tu := utf16.Encode([]rune(wire)), utf16.Encode([]rune(text))
	var out []Effect
	from := 0
	for _, e := range fx {
		if e.Offset < 0 || e.Length <= 0 || e.Offset > len(wu)-e.Length {
			continue
		}
		word := wu[e.Offset : e.Offset+e.Length]
		for i := from; i+len(word) <= len(tu); i++ {
			if slices.Equal(tu[i:i+len(word)], word) {
				out = append(out, Effect{Offset: i, Length: e.Length, Emoji: e.Emoji})
				from = i + len(word)
				break
			}
		}
	}
	return out
}
