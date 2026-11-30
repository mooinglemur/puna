// The chat input's suggestions, run whole against a small fake page.
//
// What matters most is what the list must not do: swallow an Enter meant to send, answer for a slot
// or a word the reader has moved on from, or leave a stale list over the feed.
"use strict";

const fs = require("fs");
const path = require("path");

const source = fs.readFileSync(path.join(__dirname, "..", "..", "static", "chat-suggest.js"), "utf8");

function element() {
  const node = {
    children: [],
    attrs: {},
    listeners: {},
    hidden: true,
    textContent: "",
    setAttribute: (k, v) => (node.attrs[k] = v),
    removeAttribute: (k) => delete node.attrs[k],
    addEventListener: (event, handler) => (node.listeners[event] = handler),
    appendChild: (child) => node.children.push(child),
    replaceChildren: (...next) => (node.children = next),
    scrollIntoView() {},
    focus() {},
  };
  return node;
}

function page(answer, slots = ["3"]) {
  const text = element();
  text.value = "";
  const slot = element();
  slot.tagName = slots.length > 1 ? "SELECT" : "INPUT";
  slot.value = slots[0];
  const form = element();
  form.elements = { text, slot };
  form.dataset = { slots: "/journal/one/slot/" };
  const list = element();
  const asked = [];
  const timers = [];
  new Function("document", "fetch", "setTimeout", "clearTimeout", source)(
    {
      getElementById: (id) => ({ "journal-chat": form, "chat-suggestions": list })[id],
      createElement: element,
    },
    (url) => {
      asked.push(url);
      return answer(url);
    },
    (fn) => timers.push(fn) - 1,
    (id) => {
      if (id !== null && id !== undefined) timers[id] = null;
    }
  );
  const settle = () => new Promise((resolve) => setTimeout(resolve, 0));
  const env = { text, slot, form, list, asked, settle };
  env.labels = () => (list.hidden ? [] : list.children.map((c) => c.textContent));
  env.fire = async () => {
    timers.splice(0).forEach((fn) => fn && fn());
    await settle();
  };
  env.type = async (value) => {
    text.value = value;
    text.listeners.input();
    await env.fire();
  };
  // Answers whether the key was taken.
  env.key = (key, more = {}) => {
    let taken = false;
    text.listeners.keydown({ key, preventDefault: () => (taken = true), ...more });
    return taken;
  };
  return env;
}

const names = (...list) => () =>
  Promise.resolve({ ok: true, json: () => Promise.resolve({ names: list }) });

exports.run = async function (t) {
  let p = page(names("Sword Beam", "Progressive Sword"));
  await p.type("hello");
  t.check("ordinary chat offers nothing", p.labels().length === 0 && p.asked.length === 0);
  await p.type("why !hint though");
  t.check("nor does a command in the middle of a line", p.labels().length === 0);

  await p.type("!");
  t.check("a bang offers the commands", p.labels()[0] === "!hint" && p.labels().length === 15);
  t.check("but never !admin", !p.labels().includes("!admin"));
  t.check("without asking the server", p.asked.length === 0);
  await p.type("!HI");
  t.check("in any case", p.labels().join() === "!hint,!hint_location");
  await p.type("!hint");
  t.check("a command that begins another still offers both", p.labels().length === 2);
  await p.type("!help");
  t.check("one fully typed offers nothing", p.labels().length === 0);

  await p.type("!hin");
  t.check("Enter is left alone with nothing highlighted", p.key("Enter") === false);
  t.check("Tab takes the first", p.key("Tab") && p.text.value === "!hint ");
  t.check("and closes the list", p.list.hidden && p.text.attrs["aria-expanded"] === "false");
  await p.type("!rele");
  p.key("Tab");
  t.check("a command taking nothing gets no trailing space", p.text.value === "!release");

  await p.type("!hint ");
  t.check("a bare !hint asks for nothing", p.asked.length === 0);
  await p.type("!hint sword & b");
  t.check(
    "it asks for the slot's items, escaped",
    p.asked[0] === "/journal/one/slot/3/names?kind=item&q=sword%20%26%20b"
  );
  t.check("and offers what came back", p.labels().join() === "Sword Beam,Progressive Sword");
  p.key("ArrowDown");
  p.key("ArrowDown");
  t.check(
    "the highlight is announced",
    p.text.attrs["aria-activedescendant"] === p.list.children[1].id &&
      p.list.children[1].attrs["aria-selected"] === "true"
  );
  p.key("ArrowDown");
  t.check("the arrows pass back through none", p.key("Enter") === false);
  p.key("ArrowUp");
  t.check("Enter takes the highlighted one", p.key("Enter") === true);
  t.check("replacing only the name", p.text.value === "!hint Progressive Sword");
  t.check("after which Enter sends", p.key("Enter") === false && p.list.hidden);

  await p.type("!hint_location att");
  t.check("locations are asked for as such", /kind=location&q=att$/.test(p.asked[1]));
  t.check("Escape closes", p.key("Escape") && p.list.hidden);
  await p.type("!hint s");
  t.check("an input method keeps its own keys", p.key("ArrowDown", { isComposing: true }) === false);
  t.check("Shift+Tab still leaves the box", p.key("Tab", { shiftKey: true }) === false);
  p.list.children[0].listeners.click();
  t.check("a click takes one", p.text.value === "!hint Sword Beam");
  await p.type("!hint s");
  p.form.listeners.submit();
  t.check("sending closes the list", p.list.hidden);
  await p.type("!hint s");
  p.text.listeners.blur();
  t.check("so does leaving the box", p.list.hidden);

  p = page(names("Progressive Sword"));
  await p.type("!hint Progressive Sword");
  t.check("a name already complete offers nothing", p.labels().length === 0);

  // Before the answer: the command list must not still be there for Tab to take.
  p = page(names("Sword Beam"));
  await p.type("!hint");
  p.text.value = "!hint s";
  p.text.listeners.input();
  t.check("the command list goes once a name is begun", p.list.hidden && !p.key("Tab"));
  await p.fire();
  t.check("and the names replace it", p.labels().join() === "Sword Beam");
  p.text.value = "!hint sw";
  p.text.listeners.input();
  t.check("names stay up while the next are fetched", !p.list.hidden);
  p.text.value = "!hint_location sw";
  p.text.listeners.input();
  t.check("but not under another command", p.list.hidden);

  // Answers out of order, and after the question has gone.
  const waiting = [];
  const held = () => new Promise((resolve) => waiting.push((...list) => names(...list)().then(resolve)));
  p = page(held);
  await p.type("!hint a");
  await p.type("!hint ab");
  waiting[1]("newer");
  await p.settle();
  waiting[0]("older");
  await p.settle();
  t.check("a late answer does not replace a newer one", p.labels().join() === "newer");
  await p.type("!hint abc");
  p.form.listeners.submit();
  waiting[2]("late");
  await p.settle();
  t.check("nor reopen the list after a send", p.list.hidden);

  p = page(held, ["3", "11"]);
  await p.type("!hint a");
  p.slot.listeners.change();
  waiting[3]("the other slot's");
  await p.settle();
  t.check("nor answer for a slot switched away from", p.list.hidden);

  p = page(() => Promise.reject(new Error("down")));
  await p.type("!hint a");
  t.check("a failed lookup is silent", p.list.hidden);
  p = page(() => Promise.resolve({ ok: false }));
  await p.type("!hint a");
  t.check("and so is a refused one", p.list.hidden);
};
