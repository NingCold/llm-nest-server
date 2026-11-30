// Email links carry secrets in the fragment. Reading a link only displays a form.
const content = document.querySelector("#content");
const title = document.querySelector("h1");
const home = content.innerHTML;
let registration;
let view = 0;

function el(tag, text) {
  const node = document.createElement(tag);
  if (text) node.textContent = text;
  return node;
}
function page(heading) {
  ++view;
  document.title = heading + " · LLM Nest";
  title.textContent = heading;
  content.replaceChildren();
}
function link(label, href) {
  const a = el("a", label); a.href = href; return a;
}
function form(label, fields, submit) {
  const f = el("form");
  for (const [name, caption, type, autocomplete, value = ""] of fields) {
    const row = el("label", caption), input = el("input");
    Object.assign(input, {name, type, autocomplete, value, required:true});
    if (name === "password") input.minLength = 10;
    if (name === "name") input.maxLength = 80;
    row.append(input); f.append(row);
  }
  const action = el("button", label), error = el("p");
  action.type = "submit"; action.className = "primary"; error.setAttribute("role","alert");
  f.append(action,error); content.append(f);
  f.addEventListener("submit", async event => {
    event.preventDefault();
    if (action.disabled) return;
    const current = view, values = Object.fromEntries(new FormData(f));
    action.disabled = true; action.textContent = "正在提交…"; error.textContent = "";
    try { await submit(values, current); }
    catch (e) { if (view === current) error.textContent = e.message; }
    finally { action.disabled = false; action.textContent = label; }
  });
}
async function send(path, body, method = "POST") {
  let r;
  try {
    r = await fetch("/api/auth/" + path, {method, credentials:"omit",
      headers:{"Content-Type":"application/json","X-LLMN-Client":"1"}, body:JSON.stringify(body)});
  } catch { throw new Error("未收到站点响应。请检查网络和邮箱后再试。"); }
  const data = r.status === 204 ? {} : await r.json().catch(() => ({}));
  if (!r.ok) throw new Error(data.message || "提交失败，请稍后重试。");
  return data;
}
function complete(heading, message) {
  registration = undefined;
  history.replaceState(null, "", "/");
  page(heading); content.append(el("p",message)); title.focus();
}
function inbox(email, notice) {
  page("请查看验证邮件");
  content.append(el("p", notice || "验证邮件已发送至 " + email + "。请打开邮件链接，确认完成注册。"));
  form("重新发送", [], async (_, stamp) => {
    await send("resend",registration);
    if (view === stamp) inbox(email, "验证邮件已重新发送至 " + email + "。");
  });
  content.append(link("更正邮箱","#/correct")); title.focus();
}
function render(focus = false) {
  const [path, query] = location.hash.slice(1).split("?");
  const params = new URLSearchParams(query);
  const mail = ["email","邮箱","email","email"];
  const code = ["token","邮件验证码","text","one-time-code",params.get("token") || ""];
  const pass = ["password","新密码（至少 10 个字符）","password","new-password"];
  if (path === "/register") {
    page("注册 LLM Nest");
    form("注册并发送验证邮件", [["name","名字","text","nickname"],mail,
      ["password","密码（至少 10 个字符）","password","new-password"],["invite","邀请码","text","off",params.get("invite") || ""]],
      async (v,stamp) => { const r = await send("register",v); if (view === stamp) { registration = r; inbox(v.email); } });
  } else if (path === "/correct" && registration) {
    page("更正注册邮箱");
    form("更正并重新发送",[mail],async (v,stamp) => {
      await send("registration",{...registration,email:v.email},"PATCH");
      if (view === stamp) inbox(v.email);
    });
  } else if (path === "/verify") {
    page("验证邮箱");
    content.append(el("p","确认后即可回到桌面或 Android 客户端登录。"));
    form("确认验证邮箱",params.get("token") ? [] : [code],async (v,stamp) => {
      await send("verify-email",{token:params.get("token") || v.token});
      if (view === stamp) complete("邮箱已验证","打开 LLM Nest 客户端，用这个邮箱和密码登录。");
    });
  } else if (path === "/forgot") {
    page("找回密码");
    form("发送重置邮件",[mail],async (v,stamp) => {
      await send("forgot",v);
      if (view === stamp) complete("请查看邮箱","如果这个邮箱已注册，你会收到重置密码的链接。");
    });
  } else if (path === "/reset") {
    page("设置新密码");
    form("保存新密码",params.get("token") ? [pass] : [code,pass],async (v,stamp) => {
      await send("reset",{token:params.get("token") || v.token,password:v.password});
      if (view === stamp) complete("密码已更新","请回到 LLM Nest 客户端，用新密码登录。");
    });
  } else {
    page("你的 LLM Nest 账号");
    content.innerHTML = home;
  }
  if (focus) title.focus();
}
window.addEventListener("hashchange", () => render(true));
render();
