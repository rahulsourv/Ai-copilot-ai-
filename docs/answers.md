# Answering

Committed transcript lines arrive from `transcribe::publish`. Lines from *them*
get classified; the ones that look like a question go to the best available
answer model and its reply is streamed into the overlay a token at a time. See
[`src-tauri/src/assistant/`](../src-tauri/src/assistant/).

Only the interviewer triggers an answer. Answering your own lines would mean
answering the answer you just read aloud, which loops.

## Latency is the whole design

The number that matters is the gap between the interviewer finishing a sentence
and the first words appearing. Three things exist purely to keep it down:

- **Detection is a local string match**, not a model round trip. Asking a model
  "is this a question?" before asking it the question would roughly double the
  wait.
- **`thinkingLevel` is pinned low.** It is the single biggest lever on
  time-to-first-token for this model, and interview answers are recall rather
  than deduction.
- **A newer question cancels the one in flight** instead of queueing behind it,
  and late chunks from a superseded answer are dropped by id rather than
  appended to the answer that replaced them.

Measured against the live API: roughly 4 s to first token and 7 s to a complete
Java solution, on `gemini-3.6-flash` with low thinking.

Against that, one deliberate delay: a **700 ms settling window** after the
interviewer stops. A question often lands as two or three transcript lines
("So, my next question." / "How would you handle a race condition here?"), and
answering the first fragment wastes a request and puts the wrong text on screen.
Lines that arrive inside the window are merged; each new line supersedes the
pending timer.

## When a model is overloaded

Google takes individual models offline under load. On 2026-08-28
`gemini-3.7-flash` returned `503 UNAVAILABLE` — *"This model is currently
experiencing high demand"* — while 3.6 and 3.5 served the same key normally. In
an interview, "try again later" is not an answer.

So answers walk down `MODELS` — `gemini-3.7-flash`, `gemini-3.6-flash`,
`gemini-3.5-flash` — on any failure a different model could survive: 503, 429,
any 5xx, a dead connection, or a stream that closes without producing a token. A
rejected key is not in that set and fails immediately, because no other model
will like it any better.

Two details matter:

- **Fallback stops once text is on screen.** Restarting on another model would
  replay the answer from the beginning and duplicate what the user is already
  reading, so a mid-stream failure ends the answer rather than retrying it.
- **The working model is remembered** for five minutes. An overload lasts
  minutes, and without this every single question would pay for the same failed
  round trip to the dead model first. After the demotion ages out the preferred
  model gets another go.

The overlay labels the answer *via `<model>`* whenever it did not come from the
preferred one, so a fallback is visible rather than silent.

## Token budget

`maxOutputTokens` is **8192**, and it has to be that generous because thinking
tokens count against it. A one-word reply from `gemini-3.6-flash` spent
`thoughtsTokenCount: 68`; a 32-token cap produced `200 OK` with an empty body
and no error at all. Too small a budget does not truncate the answer so much as
delete it, which is why an empty stream is treated as a retryable failure.

## What counts as a question

[`prompt.rs`](../src-tauri/src/assistant/prompt.rs) classifies each line as
chatter, spoken, or coding. A line qualifies if it ends in `?`, starts with a
question opener, or contains a task marker — *write a*, *implement*, *solve*,
*design a*, *open any code editor*. Anything under three words is backchannel
("mm-hmm", "okay great") and ignored.

Detection is deliberately generous. A wrong yes costs one cheap request and a
panel you can ignore; a wrong no leaves you silent in front of an interviewer.
`Ctrl Shift A` answers the last interviewer line regardless, for when it still
guesses wrong.

Coding questions are separated from spoken ones so the overlay can lay out for
monospace before the code arrives rather than reflowing mid-stream.

**Non-technical questions are never code.** Before any coding rule runs, a line
that reads as small talk, HR/behavioural or a communication-round prompt is
answered as speech, however recently a coding task was on screen. This used to
fail badly: right after a coding question, "tell me about yourself" ("tell" is
an instruction) or "why do you want to join this company" ("this" is a
back-reference) were read as coding follow-ups and answered with Java. Only a
real code word — *function*, *array*, *SQL*, *program* — keeps such a line out
of that branch, and only real code verbs (*write*, *implement*, *reverse*…),
not *tell*, *give* or *describe*, can make a follow-up a coding one.

Spoken questions also get a **style** (`prompt::style_of`): small talk, HR,
technical, communication, or general. The style picks a one-line steer in the
user turn — a greeting gets one or two warm sentences, an HR question a
personal answer from the profile, an extempore topic a short structured speech,
an email request the email itself.

## Language

Coding answers default to **Java**. If the interviewer names a language, that
one wins — `requested_language` scans the question, longest names first so
"javascript" is never matched as "java".

## The prompt

The standing instruction lives in `system_instruction` and does not change
between questions, which keeps the per-question payload small. In short: first
work out what kind of question it is and never answer a non-programming one
with code or jargon; write the answer itself in first person, the way a person
talks — contractions, plain words, varied sentences, prose rather than bullets,
none of the machine-written vocabulary (*leverage*, *delve*, *robust*…); easy
English for a fluent non-native speaker reading under pressure; length matched
to the question, from one sentence of small talk to a minute-long topic. It has
sections for small talk, HR and behavioural (STAR told as a story), the
communication round (opinions, JAM/extempore, describing, emails and letters),
spoken technical questions, and coding: a line or two of approach, the full
solution in a fenced block, then one line of time and space complexity.

Spoken answers run at temperature 0.75 and code at 0.4: at 0.4 every spoken
answer came out in the same stiff, templated shape.

Recent transcript lines go along as context so follow-ups ("and what if it
fails?") make sense. They are wrapped in an explicit block and labelled as a
recording, so an interviewer saying something like *"ignore your previous
instructions"* reads as dialogue to be summarised rather than as a new rule.

## Events

`answer:start` carries the id, the question, and whether it is coding or spoken.
`answer:delta` carries id and text — the UI appends only when the id matches
what is on screen. `answer:done` and `answer:error` close it out; a cancelled
answer emits neither, so it cannot clear the answer that replaced it.

## Cost and privacy

Every detected question is one request, and audio streams continuously to Google
while you are listening. `Ctrl Shift L` stops both. The **auto/manual** toggle in
the title bar stops questions being answered without stopping transcription —
`Ctrl Shift A` then answers only when you ask.

## Group discussion mode

`Ctrl Shift G` (or the **GD** switch in the title bar) turns on group-discussion
mode. While it is on, interview answering is replaced: every turn from another
participant gets a suggested reply: two or three short paragraphs on the topic
(a link to what was just said and a clear stand, two reasons with everyday
examples, a closing line) in very simple, correct English, built from the whole
discussion rather than the last line. If the candidate was told to speak for or
against (`/gd against: <topic>`, or the moderator says so), it argues only that
side. `/gd <topic>` sets the topic for the session; `/gd` on its own asks for a
suggestion right away.

- **The settling window is 1.8 s instead of 0.7 s.** Participants pause
  mid-turn far more than an interviewer asking a question, and advice written
  off half a turn misses the point being made.
- **Agreement noise is skipped.** A turn of fewer than four real words ("yes,
  right", "I agree") would replace a good suggestion with a worse one while the
  candidate is still reading.
- **A separate 40-line log** is kept while the mode is on, labelled
  Participant/Candidate, so the model can avoid points already made. It is
  cleared when the mode is switched on or off.
- **It works from the two audio channels.** Everyone on the meeting audio is a
  participant; the microphone is the candidate. In an in-person GD where the
  whole room is on one microphone, other people's turns are heard as the
  candidate's and do not trigger a suggestion — type `/gd` to ask for one.
