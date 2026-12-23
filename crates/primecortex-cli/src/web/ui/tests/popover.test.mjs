import assert from "node:assert/strict";
import { test } from "node:test";

globalThis.document ??= { getElementById: () => null };
const { popoverPlace } = await import("../js/popover.js");

const area = { left: 260, top: 52, right: 686, bottom: 760 };
const inside = (at, box, height) => {
  const top = at.top === undefined ? box.bottom - at.bottom - Math.min(height, at.maxHeight) : box.top + at.top;
  assert.ok(top >= area.top, `top ${top}`);
  assert.ok(top + Math.min(height, at.maxHeight) <= area.bottom, "bottom");
  assert.ok(box.left + at.left >= area.left, "left");
  assert.ok(box.left + at.left + at.width <= area.right, "right");
};

test("a popover stays inside the chat wherever the message box is", () => {
  for (const top of [200, 420, 700]) {
    for (const left of [270, 380, 600]) {
      for (const [width, height] of [[340, 438], [340, 720], [600, 300]]) {
        const button = { left, right: left + 80, top, bottom: top + 28 };
        inside(popoverPlace({ width, height, alignRight: true }, button, area, button), button, height);
      }
    }
  }
});

test("it opens upwards while there is room", () => {
  const button = { left: 500, right: 600, top: 700, bottom: 728 };
  const at = popoverPlace({ width: 340, height: 400, alignRight: true }, button, area, button);
  assert.equal(at.bottom, 36);
  assert.equal(at.top, undefined);
});
