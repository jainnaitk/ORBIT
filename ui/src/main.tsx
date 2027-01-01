import { Component, lazy, Suspense, type ErrorInfo, type ReactNode } from "react";
import ReactDOM from "react-dom/client";
import "./tokens.css";
import "./index.css";

interface ErrorBoundaryState {
  error: Error | null;
}

class RootErrorBoundary extends Component<{ children: ReactNode }, ErrorBoundaryState> {
  state: ErrorBoundaryState = { error: null };

  static getDerivedStateFromError(error: Error): ErrorBoundaryState {
    return { error };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    console.error("ORBIT UI crashed:", error, info.componentStack);
  }

  render() {
    if (this.state.error) {
      return (
        <div className="h-screen w-screen flex flex-col items-center justify-center gap-3 bg-[#06080F] text-[#F1F4FA] p-6 text-center select-none">
          <div className="text-sm font-semibold">ORBIT hit a display error</div>
          <div className="text-xs text-[#9AA5C4] max-w-md break-words">
            {this.state.error.message || "Unexpected rendering error"}
          </div>
          <button
            type="button"
            onClick={() => window.location.reload()}
            className="mt-1 px-4 py-1.5 rounded-full text-xs font-medium bg-white/10 hover:bg-white/20 border border-white/15 transition-colors"
          >
            Reload ORBIT
          </button>
        </div>
      );
    }
    return this.props.children;
  }
}

function isTrayPopupWindow(): boolean {
  if (typeof window === "undefined") return false;
  try {
    const internals = (window as unknown as {
      __TAURI_INTERNALS__?: { metadata?: { currentWindow?: { label?: string } } };
    }).__TAURI_INTERNALS__;
    if (internals?.metadata?.currentWindow?.label === "tray_popup") {
      return true;
    }
  } catch {
    // Ignore outside Tauri
  }
  return new URLSearchParams(window.location.search).get("view") === "tray";
}

const LazyApp = lazy(() => import("./App"));
const LazyTrayPopup = lazy(() =>
  import("./components/TrayPopup").then((m) => ({ default: m.TrayPopup }))
);

const isTray = isTrayPopupWindow();

if (typeof document !== "undefined") {
  document.addEventListener("contextmenu", (e) => {
    const target = e.target as HTMLElement | null;
    if (
      target &&
      (target.tagName === "INPUT" ||
        target.tagName === "TEXTAREA" ||
        target.isContentEditable)
    ) {
      return;
    }
    e.preventDefault();
  });
}

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <RootErrorBoundary>
    <Suspense fallback={null}>{isTray ? <LazyTrayPopup /> : <LazyApp />}</Suspense>
  </RootErrorBoundary>
);
