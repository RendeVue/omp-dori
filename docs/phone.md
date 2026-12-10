# Phone calls

Cataly can phone you when it needs an answer from you and you have not given one. It calls through
your own carrier account (Twilio, or 한국AI통신 in Korea) and talks with OpenAI's GPT-Live, then takes
your answer back into its work. Calls go out only: you calling Cataly's number and Cataly answering
is not supported yet.

Phone calls are off by default. They cost money on two providers (see [Costs](#costs)). The settings
are in [configuration](config.md#phone).

## What it does and when Cataly calls

Cataly calls only for a question whose missing answer stops work and that you have not answered.
Examples: approving a release right before it ships, confirming a payment or an amount, a
verification step only you can do. It asks in the channel first. If you do not answer in that room,
it calls after `escalate_after`: 30 minutes by default; 1 hour and "at once" (`"0s"`) are common
choices. With `"0s"` the call goes out as soon as the hours allow, with no wait. A reply from you
in that room before the wait is over cancels the call, and a waiting call
survives a hub restart. All calls stay within your call hours.

Cataly never calls for progress reports, completion notices, questions that can wait, or news.

You can edit these rules in your own words. `call_for` lists lines about when to call, and
`skip_for` lists what never makes a call. Ask Cataly: "call me about failed payments", "never call
me about test failures".

It never hangs up first. The call ends when you say so ("hang up", "that's all"; in Korean "끊어",
"끊자", "그만 하자"), when you hang up, after `idle_ask` of silence (2 minutes) and a question
"shall I hang up?" followed by `idle_end` more silence (1 minute), or at `max_call` (30 minutes).
Then it hands your answer back to itself as an `[event phone.ended]`.

## Calling someone else for you

You can ask Cataly to call another person for an errand, for example to confirm a booking or pass on
a short message. Cataly never does this on its own: it first confirms the number and the purpose with
you in the chat, and the call goes out only with your confirming message. Say what the call is for
and what to say or ask (at least 10 characters), and give the number in international form, such as
`+821000000199` or `+442079460199`.

Rules:

- Refused: your own phone (`to`), Cataly's own carrier number (`from`), and anything not in E.164 form.
- Quiet hours of the person called: `others_quiet_hours`, `["daily 21:00-09:00"]` by default, in their
  zone. Cataly uses your `zone` when the number has the same country calling code as your phone
  (`to`); otherwise it needs the callee's zone (IANA name) for the call.
  Inside quiet hours the call is refused and Cataly names the next allowed time. There is no override.
- Limits: `others_max_call` (3 minutes by default, 1 to 10) ends the call at that length;
  `others_daily_calls` (5 a day by default; `0` turns calls to other people off) is counted apart from
  `daily_calls`. One call at a time, shared with calls to you.

On the call, Cataly says in its first words that it is your AI assistant calling at your request. It
never pretends to be human and says yes at once if asked whether it is an AI. It never impersonates a
person or an organization, never threatens, harasses, insults or deceives, and does not make sales
pitches; it skips such parts of your instructions. It never asks for personal data (ID numbers, cards,
passwords, codes). If the person is upset, alarmed or confused, or asks it to stop, it says again that
it is an AI assistant, apologizes and ends the call. These rules come before your instructions.

When the purpose is done, Cataly says "Thank you. Goodbye." ("감사합니다. 이만 끊겠습니다.") and hangs
up (`ended_by` is `cataly-ended`). If the person says goodbye first, Cataly says its goodbye and hangs
up (`callee-ended`). Cataly speaks first as soon as the person answers, even if they say nothing.
After 15 seconds of silence it asks once "Hello, can you hear me?" ("여보세요, 제 말 들리세요?") and
ends after 15 more (or sooner when `idle_ask`/`idle_end` are shorter). You get the usual `[event phone.ended]`: `answer` is what the person said in reply, and
`summary` is how the call went, including whether they were upset. Status shows "a call to …0199 for
the owner: <instructions>".

Laws on calls differ by country: advertising and telemarketing calls, robocalls and AI voices are
restricted in many places (for example, the US TCPA limits AI-voice calls without prior consent, and
Korea's 정보통신망법 limits advertising calls, including at night). Cataly's calls to others are for
your personal errands, never bulk or sales calls. You are responsible for following the rules where the
person lives. This is not legal advice.

## Calling Cataly

With 한국AI통신 and `inbound = true`, the hub keeps the 070's agent connection and answers when you
call that number from your own phone (`to`). Cataly says "Yes, … This is Cataly." ("네, …. Cataly입니다."),
listens, repeats your request back, and passes it to itself after the call as an `[event phone.ended]`
whose `answer` is your request. It ends only when you say so or hang up, as on its own calls. A call
from any other number, or while another call runs, is refused as busy. These calls do not count
toward `daily_calls`. `phone.status` shows whether the line is held. Twilio does not answer calls yet.

Ask a question on such a call ("현황 보고해 줘", "what did the build say?") and the phone side does not
guess: it says once that it is checking, and Cataly (in the chat) gets it as an `[event phone.question]`
with the conversation so far, answers with `phone.reply`, and the reply is said to you on the call.
With no reply in 60 seconds you hear that the answer comes in the chat after the call; a reply that
arrives later while you are still on the line is still said. For status there is a faster path: Cataly
keeps a short spoken summary with `phone.brief`, and a call within 3 hours of it answers status
questions from it at once, saying how old it is. An answer is said on its own, without "I'll pass it on":
that is said only for a task you give, which goes to Cataly after the call.

Cataly knows it is you only by the caller's number, and caller numbers can be forged. So what is said
on an incoming call is never taken as a written instruction: Cataly confirms the request in the chat,
in writing, before acting on anything irreversible.

Only one program can hold the 070's agent connection: turn `inbound` on only when no other
voice-agent program uses that number.

## Choosing a carrier

`[phone] provider` picks who places the call:

- `twilio` (the default): a Twilio number. Works in most countries.
- `koreaaitel`: 한국AI통신 (koreaaitel.com, TeamLearners Inc.). A Korean 070 number, domestic rates and
  no international call.

Cataly recommends 한국AI통신 if you live in Korea and Twilio elsewhere. Both carry the same GPT-Live
conversation; only the account, the number and the keys differ.

## Call hours

Three tiers decide when a call may happen:

| Tier | Key | Meaning |
|---|---|---|
| Call | `call_hours` | Cataly may call. Required. |
| Avoid | `avoid_hours` | Only a truly urgent call, and Cataly records the reason. |
| Never | `never_hours` | No call. An escalation waits for the next call time. |

Precedence: never beats avoid, avoid beats call. Any time outside every call window counts as avoid.
An escalation in avoid hours calls only with a reason of at least 10 characters; in never hours it
waits for the next call time (with `escalate_after = "0s"` the call is refused then, and Cataly asks
in the channel instead).
Your own test call ("call me now, as a test") works at any hour.

A window is `<days> HH:MM-HH:MM`:

- Days are `mon` to `sun`, ranges (`mon-fri`), lists (`sat,sun`), `daily`, `*`, `weekdays`,
  `weekends`. With no days the window is daily.
- An end earlier than the start runs past midnight and belongs to the start day:
  `daily 22:00-07:00`. `24:00` is allowed as an end.

```toml
call_hours  = ["mon-fri 09:00-21:00", "sat,sun 10:00-20:00"]
avoid_hours = ["mon-fri 08:00-09:00"]
never_hours = ["daily 23:00-07:00"]
zone        = "America/New_York"
```

`zone` is an IANA time zone; it defaults to the machine's. Other limits: one call at a time, and
`daily_calls` calls per local day (6 by default; `0` for no cap).

To change them later, tell Cataly: "change my call hours" or "전화 시간 바꿔줘".

## Setting it up by talking to Cataly

Say "set up phone calls" or "전화 오게 세팅해줘". Cataly asks in this order:

0. The carrier: Twilio or 한국AI통신.
1. Hours: ① when it may call, ② when to avoid, ③ when never.
2. ④ The conditions: when to call and what never makes a call (`call_for`, `skip_for`).
3. How long a channel question waits before the call (`escalate_after`).
4. The keys and numbers, then a summary of everything, and an offer of a test call.

Cataly needs:

- for Twilio: an Account SID and Auth Token, and a Twilio number that can make voice calls,
- for 한국AI통신: an Account ID and API Key (console: 개발자 › API 키), and your 070 number,
- an OpenAI API key (with prepaid credits on its project),
- your own phone number in international form, for example `+15555550100`.

You can paste the keys into the chat. Cataly saves them to owner-only files (`secrets/twilio` or
`secrets/koreaaitel`, and `secrets/phone-key` next to the config file, mode `600`) and the rest into `[phone]`. Delete the
chat message that held a key afterwards. Cataly's reply reminds you. Phone calls turn on once the
numbers, keys and call hours are all set, and Cataly runs live checks: the Twilio account type (for 한국AI통신, that the 070 number is in the account), that
the number is yours and can call, and that the OpenAI key reaches the speech model.

## Letting Cataly set up the accounts with its browser

If you have no accounts yet, Cataly can use its browser to do it. It asks first. It can sign up,
create keys, buy a number, save the keys and make a test call. Rules it follows:

- Every step that costs money (a top-up, a number) waits until you approve the amount.
- Steps only you can do are handed to you: identity verification, card entry if you prefer to type
  it yourself, two-step verification.
- For 한국AI통신 it signs up at platform.koreaaitel.com/register. The terms and the identity
  verification are yours. It tells you the plan price and chooses a plan only after your OK, issues
  the 070 number, and creates an API key; the SMS code goes to your phone, and you read it to
  Cataly or enter it. It then copies the Account ID and API key into `phone.setup`.
- It turns auto-recharge off and sets spending limits on both providers.

Cataly never changes passwords or two-step verification settings.

## Setting up by hand

### Twilio

1. Sign up at twilio.com.
2. Upgrade the account. A trial account blocks `<Stream>`, which real-time talk needs. The upgrade
   needs a minimum top-up ($20 at the time of writing).
3. Buy a voice-capable number. In some countries this first needs a regulatory identity profile
   (Trust Hub), and sometimes an identity verification by the person themself.
4. Copy the Account SID and Auth Token from the console, or create an API key (`SK…` and its
   secret).
5. Turn auto-recharge off and set a spending limit.

Save them in `secrets/twilio` next to the config file, mode `600`:

```
account_sid=AC00000000000000000000000000000000
auth_token=replace-with-your-token
```

(or keep the `account_sid` line and use `api_key=SK…` and `api_secret=…` lines instead of `auth_token`;
setting up by talking to Cataly saves the Auth Token form). The values above are fake.

### 한국AI통신

1. Sign up at https://platform.koreaaitel.com/register and verify your identity with a Korean
   mobile phone in your own name. With no Korean mobile, write to hello@koreaaitel.com. A business
   account also needs business verification.
2. Choose a plan (see [Costs](#costs)); a 7-day trial after verification includes one 070 number.
3. Get a 070 number in the console (전화번호 › 내 번호).
4. Create an API key in the console (개발자 › API 키); an SMS code confirms it. Note the Account ID.
5. If you turned on an IP allowlist in the console, allow your machine.

Save them in `secrets/koreaaitel` next to the config file, mode `600` (fake values):

```
account_id=acc_0000000000
api_key=replace-with-your-key
```

Config: `provider = "koreaaitel"`, `from = "+827000000111"`, `to = "+821000000100"`. Enter numbers in
E.164; Cataly sends them in domestic form (070…, 010…).

How a call works: no tunnel and no `cloudflared`; nothing on your machine is reachable from outside,
and every connection goes out from it. Per call, Cataly opens the number's agent control WebSocket,
then asks the carrier's API for the call. When you answer, the control connection hands Cataly a
one-time media URL and Cataly opens that media WebSocket itself. The control connection closes
when the call ends. The carrier has no per-call time limit, so Cataly ends the call itself at
`max_call` after you answer. Carrier recording is off for every call. Calls coming in to the 070
during a Cataly call are refused (busy).

### OpenAI

1. Create a project and an API key in the OpenAI platform.
2. Add prepaid credits to the project. The key does not work without them.
3. Turn auto-recharge off and set a spending limit.
4. Save the key alone in `secrets/phone-key`, mode `600`.

### cloudflared

Only Twilio needs this; 한국AI통신 does not. Each Twilio call opens a quick tunnel so Twilio can reach
the call's local listener. Install `cloudflared`:

- macOS: `brew install cloudflared`
- Linux: Cloudflare's package for your distribution, or its release binary placed on your `PATH`.

If it is not on `PATH`, set `[phone] cloudflared` to its path.

### Config

```toml
[phone]
enabled = true
provider = "twilio"                     # or "koreaaitel"
to = "+15555550100"
from = "+15555550101"
call_hours = ["mon-fri 09:00-21:00", "sat,sun 10:00-20:00"]
zone = "America/New_York"
escalate_after = "30m"
```

Then ask Cataly to check phone status.

### Pitfalls

- A Twilio trial account blocks `<Stream>`; upgrade it.
- 한국AI통신: identity verification needs a Korean mobile in your own name; a business account also
  needs business verification. Errors: 403 means no plan (the trial counts as one), 409 means
  verification is pending, 422 means the number quota is used. A key scoped to specific numbers
  refuses calls from other numbers (403 `number_not_in_key_scope`). An IP allowlist in the console
  must allow your machine.
- Buying a number may need a Trust Hub identity profile first, and in some countries an identity
  verification by you.
- Korea has no Twilio local numbers for this. A US number calls a Korean phone as an international
  call; 한국AI통신 avoids that.
- Do not share the 070 with another voice-agent program. When another program already holds the
  number's agent connection, 한국AI통신 sends the answered call's media to that program: the call is
  silent for Cataly, which ends it after 12 seconds with "another program holds this number's agent
  connection". Stop the other program while Cataly calls.
- (Twilio) A brand-new quick-tunnel name can take a moment to resolve. Cataly checks it through public DNS
  itself and waits.
- Turn auto-recharge off and set spending limits on both providers.
- OpenAI needs prepaid credits on the project.

## Costs

These are examples as of 2026-12. Prices change; check the providers' pages:
[Twilio](https://www.twilio.com/en-us/voice/pricing) and
[한국AI통신](https://koreaaitel.com/pricing) and
[OpenAI](https://openai.com/api/pricing/).

| Item | Example price (as of 2026-12) |
|---|---|
| Twilio outbound to a Korean mobile | about $0.0524 per minute |
| Twilio Media Streams | $0.0044 per minute |
| A US local number | about $1.15 per month |
| 한국AI통신 personal plan | ₩5,000 per month (VAT incl.): one 070 number, 50 outgoing and 500 incoming minutes |
| 한국AI통신 trial | 7 days after identity verification, one 070 number |
| GPT-Live 1.1 | about $0.05 per minute while speaking, $0.02 per minute idle |

Worst case for a 30-minute call is roughly Twilio $1.7 plus GPT-Live $1.5. The `max_call` cap bounds
every call, and `daily_calls` bounds the day. The small answer-reading model adds a little more.

### Country notes

Twilio's rates and number rules differ by country. In Korea, 한국AI통신 with a 070 number is the simpler choice. With Twilio you use a US number: the call to your phone
is an international call at that country's rate, and your carrier may show an unfamiliar number.
Save the number in your contacts so you recognise it.

## Privacy

- Calls to other people keep only the last four digits of their number in records and results
  (`callee: "…0199"`); the full number is never written to the call records.
- Records are stored in the state folder, by default `~/.local/state/cataly/phone/`: `<id>.jsonl`
  (every speech fragment as it arrives), `<id>.live.json` (the conversation so far), `<id>.json`
  (the result: question, answer, summary, transcript, why it ended) and, with Twilio only,
  `<id>.tunnel.log`. Waiting escalations (their questions) are in `pending.json` in the same folder.
- Audio goes to OpenAI with `store: false`. Twilio does not record the call, and for 한국AI통신 recording is turned off per call.
- Cataly removes records older than `keep_days` (30 by default). `keep_days = 0` removes each
  record once Cataly has received the event.
- To delete records now, remove the files in that folder.
- The keys are in `secrets/twilio` or `secrets/koreaaitel`, and `secrets/phone-key`, readable only by you. Twilio and OpenAI
  keep their own account logs under their own policies.

## Turning it off and undoing it

1. Set `enabled = false` in `[phone]`. The hub lets go of the 070's line within a minute; nothing else needs stopping.
2. Delete `secrets/twilio` or `secrets/koreaaitel`, and `secrets/phone-key`, and the `phone/` records if you want them gone.
3. Release the Twilio number, or cancel the 한국AI통신 plan and number, so it stops billing.
4. Revoke the Twilio token or API key, or the 한국AI통신 API key, and the OpenAI key.
5. Remove the card or close the account if you will not use them again.

## Troubleshooting

Ask Cataly for phone status, or run the `phone.status` operation. It shows the settings, hours,
conditions, what is missing (keys, numbers, hours, and `cloudflared` for Twilio), live checks, the running call, the
pending escalations and the last result.

- **Twilio account is Trial.** Upgrade it; `<Stream>` is blocked on trial accounts.
- **`cloudflared` missing (Twilio).** Install it as above, or set `[phone] cloudflared` to its path.
- **Tunnel slow to come up (Twilio).** A new quick-tunnel name can take a moment to resolve. Cataly checks
  through public DNS and waits; if the call still fails, read `<id>.tunnel.log` in the records
  folder.
- **No answer.** The result ends as `call-no-answer`. Check `to`, that your phone accepts calls from
  unknown or international numbers, and `ring` (30 seconds by default).
- **No call came for a question.** Check the hours (`phone.status` shows the next call time), the
  daily cap, that a reply in the room did not cancel it, and your `skip_for` lines.
- **The `from` number is refused.** It must be a number on your carrier account that can make voice
  calls. For 한국AI통신, `phone.status` looks the 070 number up in the account and says "in this
  account", "not in this account" or the refusal reason.
- **OpenAI key check fails.** The key must reach the speech model and its project needs prepaid
  credits.
