// Suggestions for the feed's chat input: `!` commands, and the names `!hint` and `!hint_location`
// take.
//
// A list of its own rather than a `<datalist>`, which filters on the whole box: "!hint sword" would
// never offer "!hint Progressive Sword". Separate from `chat.js` because losing it costs a
// convenience, and the box goes on sending whatever is typed.
(function () {
  "use strict";

  var form = document.getElementById("journal-chat");
  var list = document.getElementById("chat-suggestions");
  if (!form || !list) return;

  var text = form.elements.text;
  var slot = form.elements.slot;

  // pahoa's command list, the two this completes names for first, and what each one takes. Without
  // `!admin`, which Puna refuses from here.
  var COMMANDS = [
    ["hint", "item"],
    ["hint_location", "location"],
    ["remaining", ""],
    ["missing", "filter"],
    ["checked", "filter"],
    ["players", ""],
    ["status", "tag"],
    ["release", ""],
    ["collect", ""],
    ["countdown", "seconds"],
    ["alias", "name"],
    ["getitem", "item"],
    ["options", ""],
    ["help", ""],
    ["license", ""]
  ];

  // Long enough that a word typed at speed is one request rather than five.
  var WAIT_MS = 120;

  // What is on offer, as `{ value, label, note }`, and which one is highlighted. `-1` is none, the
  // state in which Enter still sends.
  var offers = [];
  var current = -1;
  var timer = null;
  // The command the names on offer complete, or null for none. Names for the one being typed stay up
  // while the next answer is fetched; anything else would replace what was typed with something else.
  var lead = null;
  // Moved by anything that makes an answer still on its way the wrong one.
  var asked = 0;

  function commands(typed) {
    var found = COMMANDS.filter(function (c) {
      return c[0].indexOf(typed.toLowerCase()) === 0;
    });
    // Nothing to add to a command already spelled out, unless it begins another.
    if (found.length === 1 && found[0][0] === typed.toLowerCase()) return [];
    return found.map(function (c) {
      return { value: "!" + c[0] + (c[1] ? " " : ""), label: "!" + c[0], note: c[1] };
    });
  }

  // What the text so far is asking for, or null for ordinary chat.
  function wanted(value) {
    var command = /^\s*!([a-z_]*)$/i.exec(value);
    if (command) return { offers: commands(command[1]) };
    var name = /^(\s*!(hint|hint_location)\s+)(\S.*)$/i.exec(value);
    if (!name) return null;
    return {
      lead: name[1],
      kind: name[2].toLowerCase() === "hint" ? "item" : "location",
      typed: name[3]
    };
  }

  function highlight(index) {
    current = index;
    for (var i = 0; i < list.children.length; i++) {
      list.children[i].setAttribute("aria-selected", i === index ? "true" : "false");
    }
    if (index < 0) {
      text.removeAttribute("aria-activedescendant");
      return;
    }
    text.setAttribute("aria-activedescendant", list.children[index].id);
    list.children[index].scrollIntoView({ block: "nearest" });
  }

  function draw(next) {
    offers = next;
    // `textContent`, always: the names come out of an uploaded seed.
    list.replaceChildren.apply(
      list,
      offers.map(function (offer, i) {
        var row = document.createElement("div");
        row.id = "chat-suggestion-" + i;
        row.setAttribute("role", "option");
        row.textContent = offer.label;
        if (offer.note) {
          var note = document.createElement("span");
          note.className = "hint";
          note.textContent = " " + offer.note;
          row.appendChild(note);
        }
        // Before the click, so the box never loses focus to the list.
        row.addEventListener("mousedown", function (event) {
          event.preventDefault();
        });
        row.addEventListener("click", function () {
          accept(i);
        });
        return row;
      })
    );
    list.hidden = !offers.length;
    text.setAttribute("aria-expanded", offers.length ? "true" : "false");
    highlight(-1);
  }

  function close() {
    asked++;
    clearTimeout(timer);
    lead = null;
    draw([]);
  }

  function accept(index) {
    text.value = offers[index].value;
    close();
    text.focus();
  }

  function ask(want) {
    if (lead !== want.lead) close();
    lead = want.lead;
    var mine = ++asked;
    clearTimeout(timer);
    timer = setTimeout(function () {
      fetch(
        form.dataset.slots +
          encodeURIComponent(slot.value) +
          "/names?kind=" +
          want.kind +
          "&q=" +
          encodeURIComponent(want.typed),
        { headers: { Accept: "application/json" }, redirect: "manual" }
      )
        .then(function (response) {
          return response.ok ? response.json() : { names: [] };
        })
        .then(function (body) {
          if (mine !== asked) return;
          var names = body.names || [];
          // The one name on offer is the one already typed.
          if (names.length === 1 && names[0] === want.typed) names = [];
          draw(
            names.map(function (name) {
              return { value: want.lead + name, label: name, note: "" };
            })
          );
        })
        .catch(function () {
          // Silence is correct: the name can still be typed, and the room says if it is wrong.
          if (mine === asked) draw([]);
        });
    }, WAIT_MS);
  }

  function update() {
    var want = wanted(text.value);
    if (!want) return close();
    if (want.offers) {
      close();
      draw(want.offers);
      return;
    }
    ask(want);
  }

  text.addEventListener("input", update);

  text.addEventListener("keydown", function (event) {
    // An input method's own Enter and arrows belong to it.
    if (event.isComposing || !offers.length) return;
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      var step = event.key === "ArrowDown" ? 1 : -1;
      // Through "none" at either end, so the arrows can always get back to just sending.
      var places = offers.length + 1;
      highlight(((current + 1 + step + places) % places) - 1);
    } else if (event.key === "Tab" && !event.shiftKey) {
      event.preventDefault();
      accept(current < 0 ? 0 : current);
    } else if (event.key === "Enter" && current >= 0) {
      event.preventDefault();
      accept(current);
    } else if (event.key === "Escape") {
      event.preventDefault();
      close();
    }
  });

  text.addEventListener("blur", close);
  form.addEventListener("submit", close);
  // The names belong to the slot they were asked for.
  if (slot.tagName === "SELECT") slot.addEventListener("change", close);
})();
