// The feed's chat input, run whole against a small fake page.
//
// The properties worth holding are about what survives a send: a refused line stays in the box, a
// sent one leaves it, text typed meanwhile is never eaten, and the chosen slot is remembered per
// room and only while it is still on offer.
"use strict";

const fs = require("fs");
const path = require("path");

const source = fs.readFileSync(path.join(__dirname, "..", "..", "static", "chat.js"), "utf8");

function page({ slots, store = {}, action = "/journal/one/chat", answer }) {
  const listeners = {};
  const on = (name) => (event, handler) => {
    listeners[name + ":" + event] = handler;
  };
  const text = { value: "", focus() {} };
  const slot =
    slots.length > 1
      ? {
          tagName: "SELECT",
          options: slots.map((value) => ({ value })),
          value: slots[0],
          addEventListener: on("slot"),
        }
      : { tagName: "INPUT", value: slots[0], addEventListener: on("slot") };
  const send = { disabled: false };
  const form = {
    hidden: true,
    elements: { text, slot },
    querySelector: () => send,
    getAttribute: () => action,
    addEventListener: on("form"),
  };
  const dismiss = { addEventListener: on("dismiss") };
  const replies = { hidden: true, className: "", querySelector: () => dismiss };
  const replyText = { textContent: "" };
  const byId = {
    "journal-chat": form,
    "journal-replies": replies,
    "journal-reply-text": replyText,
  };
  const sent = [];
  const env = { text, slot, send, form, replies, replyText, sent, store, listeners };
  env.now = 0;
  new Function("document", "window", "fetch", "setTimeout", "Date", source)(
    { getElementById: (id) => byId[id] },
    {
      PunaToggles: {
        recall: (key) => store[key] || "",
        remember: (key, value) => {
          store[key] = value;
        },
      },
    },
    (url, options) => {
      sent.push({ url, options });
      if (env.during) env.during();
      return answer(url, sent.length);
    },
    // A wait passes at once, and moves the clock by what it was for.
    (fn, ms) => {
      env.now += ms;
      setTimeout(fn, 0);
    },
    { now: () => env.now }
  );
  env.settle = async () => {
    for (let i = 0; i < 20; i++) await new Promise((resolve) => setTimeout(resolve, 0));
  };
  env.say = async (line) => {
    text.value = line;
    listeners["form:submit"]({ preventDefault() {} });
    await new Promise((resolve) => setTimeout(resolve, 0));
  };
  return env;
}

const json = (body) => () =>
  Promise.resolve({ ok: true, type: "basic", json: () => Promise.resolve(body) });

exports.run = async function (t) {
  let p = page({ slots: ["3"], answer: json({ ok: true, lines: [] }) });
  t.check("the form is revealed", p.form.hidden === false);
  await p.say("hello & <b>");
  t.check("it posts to the form's own action", p.sent[0].url === "/journal/one/chat");
  t.check(
    "it sends the slot and the text",
    p.sent[0].options.body.get("slot") === "3" &&
      p.sent[0].options.body.get("text") === "hello & <b>"
  );
  t.check("a sent line leaves the box", p.text.value === "");
  t.check("nothing to reply shows nothing", p.replies.hidden === true);
  t.check("the button is usable again", p.send.disabled === false);

  await p.say("   ");
  t.check("a blank line is not sent", p.sent.length === 1);

  p = page({ slots: ["3"], answer: json({ ok: true, lines: ["one", "two"] }) });
  await p.say("!players");
  t.check(
    "private replies are shown",
    p.replies.hidden === false && p.replyText.textContent === "one\ntwo"
  );
  p.listeners["dismiss:click"]();
  t.check("and can be dismissed", p.replies.hidden === true);

  p = page({ slots: ["3"], answer: json({ ok: false, lines: ["no"] }) });
  await p.say("!admin");
  t.check("a refused line stays in the box", p.text.value === "!admin");
  t.check("and says why", p.replyText.textContent === "no" && /refused/.test(p.replies.className));

  p = page({ slots: ["3"], answer: json({ ok: false, pending: true, lines: [] }) });
  await p.say("slow");
  t.check("a line still in flight is not offered for resending", p.text.value === "");
  t.check("and is not reported as refused", !/refused/.test(p.replies.className));

  // A send that outlasts its request, answered by whatever `then` says about the line.
  const pending = { ok: false, pending: true, id: "abc", lines: [] };
  const late = (then) => (url, n) => (n === 1 ? json(pending)() : then(url, n));

  p = page({ slots: ["3"], answer: late(json({ ok: true, lines: ["[Hint]: found"] })) });
  await p.say("!hint Lamp");
  await p.settle();
  t.check("a pending line is asked about by its id", p.sent[1].url === "/journal/one/chat/abc");
  t.check(
    "its reply is shown late, under the line it answers",
    p.replyText.textContent === "> !hint Lamp\n[Hint]: found" && p.text.value === ""
  );

  p = page({ slots: ["3"], answer: late(json({ ok: true, lines: [] })) });
  await p.say("hello");
  await p.settle();
  t.check("a late success with nothing to say takes the notice away", p.replies.hidden === true);

  p = page({ slots: ["3"], answer: late(json({ ok: false, lines: ["not sent"] })) });
  await p.say("!release");
  await p.settle();
  t.check("a line dropped after all comes back", p.text.value === "!release");
  t.check("and says so", /not sent/.test(p.replyText.textContent));

  let held;
  p = page({ slots: ["3"], answer: late(() => new Promise((resolve) => (held = resolve))) });
  await p.say("!release");
  p.text.value = "something else";
  held(await json({ ok: false, lines: ["not sent"] })());
  await p.settle();
  t.check("but not over something else", p.text.value === "something else");

  p = page({ slots: ["3"], answer: late(json({ ok: false, uncertain: true, lines: ["maybe"] })) });
  await p.say("!hint Lamp");
  await p.settle();
  t.check("a line that may have been sent does not come back", p.text.value === "");
  t.check("and is marked", /refused/.test(p.replies.className) && /maybe/.test(p.replyText.textContent));

  p = page({ slots: ["3"], answer: json({ ok: false, uncertain: true, lines: ["maybe"] }) });
  await p.say("!hint Lamp");
  t.check("the same when it is known at once", p.text.value === "" && p.sent.length === 1);

  const flaky = [
    () => Promise.reject(new TypeError("down")),
    () => Promise.resolve({ ok: false, status: 503 }),
    json(pending),
    json({ ok: true, lines: ["done"] }),
  ];
  p = page({ slots: ["3"], answer: late((url, n) => flaky[n - 2]()) });
  await p.say("!players");
  await p.settle();
  t.check("a restart of the web tier is waited out", /done/.test(p.replyText.textContent));

  p = page({ slots: ["3"], answer: late(() => Promise.resolve({ ok: false, status: 404 })) });
  await p.say("hi");
  await p.settle();
  t.check("a refusal to say ends it", p.sent.length === 2 && /may or may not/.test(p.replyText.textContent));

  p = page({ slots: ["3"], answer: late(() => Promise.reject(new TypeError("down"))) });
  await p.say("hi");
  for (let i = 0; i < 20; i++) await p.settle();
  t.check("and nothing is asked about forever", p.sent.length < 100 && /may or may not/.test(p.replyText.textContent));

  // A newer message is not wiped by an older line having nothing to say.
  p = page({
    slots: ["3"],
    answer: (url, n) =>
      n === 1
        ? json(pending)()
        : n === 2
          ? new Promise((resolve) => (held = resolve))
          : json({ ok: true, lines: ["newer"] })(),
  });
  await p.say("slow");
  await p.say("!players");
  held(await json({ ok: true, lines: [] })());
  await p.settle();
  t.check("an older line does not wipe a newer reply", p.replyText.textContent === "newer" && !p.replies.hidden);

  p = page({ slots: ["3"], answer: json({ ok: true, lines: [] }) });
  p.during = () => {
    p.text.value = "the next thing";
  };
  await p.say("first");
  t.check("text typed during a send survives it", p.text.value === "the next thing");

  p = page({
    slots: ["3"],
    answer: () => Promise.resolve({ ok: false, type: "opaqueredirect" }),
  });
  await p.say("hi");
  t.check("an ended session says so", /sign in/.test(p.replyText.textContent));
  t.check("and keeps the line", p.text.value === "hi" && p.send.disabled === false);

  p = page({ slots: ["3"], answer: () => Promise.reject(new TypeError("NetworkError")) });
  await p.say("hi");
  t.check("an unreachable server is put in words", /could not be reached/.test(p.replyText.textContent));

  const store = {};
  p = page({ slots: ["3", "11"], store, answer: json({ ok: true }) });
  p.slot.value = "11";
  p.listeners["slot:change"]();
  p = page({ slots: ["3", "11"], store, answer: json({ ok: true }) });
  t.check("the chosen slot is remembered", p.slot.value === "11");
  p = page({ slots: ["3", "11"], store, action: "/journal/two/chat", answer: json({ ok: true }) });
  t.check("per room", p.slot.value === "3");
  p = page({ slots: ["3", "12"], store, answer: json({ ok: true }) });
  t.check("and not once it is no longer held", p.slot.value === "3");
};
