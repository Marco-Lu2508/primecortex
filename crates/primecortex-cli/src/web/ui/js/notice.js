// Short messages that belong to no chat.
function notice(text) {
  document.querySelector(".pc-toast")?.remove();
  const el = document.createElement("div");
  el.className = "pc-toast";
  el.setAttribute("role", "status");
  el.textContent = text;
  document.body.appendChild(el);
  setTimeout(() => el.remove(), 7000);
}

export { notice };
