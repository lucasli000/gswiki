window.__ModuleLoader__.load({
  id: "dsh-gswiki",
  factory: (require) => {
    var module = { exports: {} };
    var exports = module.exports;
    Object.defineProperty(exports, Symbol.toStringTag, { value: "Module" });

    const name = "dsh-gswiki";
    const inject = [];

    const SVG_ICON = `<svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true"><circle cx="12" cy="12" r="10"/><path d="M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z"/><path d="M2 12h20"/></svg>`;

    function mountRailButton() {
      if (document.getElementById("dsh-gswiki-rail")) return;
      const nav =
        document.querySelector('nav[role="navigation"]') ||
        document.querySelector('[class*="sidebar"]') ||
        document.querySelector('[class*="rail"]') ||
        document.querySelector('[class*="nav"]');
      if (!nav) return;

      const link = document.createElement("a");
      link.id = "dsh-gswiki-rail";
      link.href = "/gswiki/";
      link.target = "_blank";
      link.title = "GS Wiki 知识宇宙";
      link.innerHTML = `${SVG_ICON}<span>知识宇宙</span>`;
      link.style.cssText = [
        "display:flex",
        "flex-direction:column",
        "align-items:center",
        "gap:4px",
        "padding:8px",
        "color:inherit",
        "text-decoration:none",
        "font-size:11px",
        "cursor:pointer",
      ].join(";");
      nav.appendChild(link);
    }

    // [修改内容→影响范围→验证方式] 按当前 Client 契约导出 apply，并由 ctx.effect
    // 对称管理 DOM 订阅与导航元素→仅影响知识宇宙入口→test/client-smoke.mjs。
    function apply(ctx) {
      ctx.effect(() => {
        const observer = new MutationObserver(mountRailButton);
        const observeBody = () => {
          if (document.body) {
            observer.observe(document.body, { childList: true, subtree: true });
          }
        };

        if (document.readyState === "loading") {
          document.addEventListener("DOMContentLoaded", mountRailButton);
        } else {
          mountRailButton();
        }
        if (document.body) {
          observeBody();
        } else {
          document.addEventListener("DOMContentLoaded", observeBody);
        }

        return () => {
          document.removeEventListener("DOMContentLoaded", mountRailButton);
          document.removeEventListener("DOMContentLoaded", observeBody);
          observer.disconnect();
          document.getElementById("dsh-gswiki-rail")?.remove();
        };
      }, "dsh-gswiki.navigation");
    }

    exports.name = name;
    exports.inject = inject;
    exports.apply = apply;
    return module.exports;
  },
});
