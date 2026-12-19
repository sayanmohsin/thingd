import { useRoute } from "vitepress";
import DefaultTheme from "vitepress/theme";
import { defineComponent, h, nextTick, onBeforeUnmount, onMounted, watch } from "vue";
import "./custom.css";

// The indicator is decorative; VitePress still owns navigation and focus.
const NavigationIndicator = defineComponent({
  setup() {
    const route = useRoute();
    let nav: HTMLElement | null = null;
    let selected: HTMLElement | null = null;
    let searchOpener: HTMLElement | null = null;

    const place = (item: HTMLElement | null) => {
      if (!nav || !item || !nav.contains(item)) {
        nav?.style.setProperty("--nav-indicator-opacity", "0");
        return;
      }
      const bounds = nav.getBoundingClientRect();
      const target = item.getBoundingClientRect();
      nav.style.setProperty("--nav-indicator-x", `${target.left - bounds.left}px`);
      nav.style.setProperty("--nav-indicator-width", `${target.width}px`);
      nav.style.setProperty("--nav-indicator-opacity", "1");
    };
    const active = () => nav?.querySelector<HTMLElement>(".active") ?? null;
    const select = (event: Event) => {
      const target = event.target;
      if (!(target instanceof Element)) {
        return;
      }
      const item = target.closest<HTMLElement>(".VPNavBarMenuLink, .VPNavBarMenuGroup");
      if (item && nav?.contains(item)) {
        selected = item;
        place(item);
      }
    };
    const reset = () => {
      selected = null;
      place(active());
    };
    const resize = () => place(selected ?? active());
    const rememberSearchOpener = (event: FocusEvent) => {
      if (event.target instanceof HTMLInputElement && event.target.id === "localsearch-input") {
        // VitePress's icon-only label has no accessible text in some browsers.
        event.target.setAttribute("aria-label", event.target.placeholder || "Search");
        event.target.removeAttribute("aria-labelledby");
      }
      if (
        event.target instanceof Element &&
        event.target.id === "localsearch-input" &&
        event.relatedTarget instanceof HTMLElement &&
        !event.relatedTarget.closest(".VPLocalSearchBox")
      ) {
        searchOpener = event.relatedTarget;
      }
    };
    const restoreSearchFocus = (event: Event) => {
      const dismissKey = event instanceof KeyboardEvent && event.key === "Escape";
      const target = event.target;
      const dismissClick =
        event instanceof MouseEvent &&
        target instanceof Element &&
        !!target.closest(".VPLocalSearchBox .back-button, .VPLocalSearchBox .backdrop");
      if ((!dismissKey && !dismissClick) || !document.querySelector(".VPLocalSearchBox")) {
        return;
      }
      const opener = searchOpener;
      window.setTimeout(() => {
        if (
          !document.querySelector(".VPLocalSearchBox") &&
          document.activeElement === document.body
        ) {
          opener?.focus();
        }
      }, 0);
    };

    onMounted(() => {
      nav = document.querySelector<HTMLElement>(".VPNavBarMenu");
      nav?.addEventListener("pointerover", select);
      nav?.addEventListener("focusin", select);
      nav?.addEventListener("pointerleave", reset);
      nav?.addEventListener("focusout", reset);
      window.addEventListener("resize", resize);
      document.addEventListener("focusin", rememberSearchOpener);
      document.addEventListener("keydown", restoreSearchFocus, true);
      document.addEventListener("click", restoreSearchFocus, true);
      place(active());
    });
    watch(
      () => route.path,
      () => void nextTick(reset)
    );
    onBeforeUnmount(() => {
      nav?.removeEventListener("pointerover", select);
      nav?.removeEventListener("focusin", select);
      nav?.removeEventListener("pointerleave", reset);
      nav?.removeEventListener("focusout", reset);
      window.removeEventListener("resize", resize);
      document.removeEventListener("focusin", rememberSearchOpener);
      document.removeEventListener("keydown", restoreSearchFocus, true);
      document.removeEventListener("click", restoreSearchFocus, true);
    });
    return () => null;
  },
});

export default {
  extends: DefaultTheme,
  Layout: () => h(DefaultTheme.Layout, null, { "layout-top": () => h(NavigationIndicator) }),
};
