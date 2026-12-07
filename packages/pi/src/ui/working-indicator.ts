import { truncateToWidth } from "@earendil-works/pi-tui";

import type { UiRegion, UiSnapshot } from "../protocol/ui-frame.js";
import type {
  CustomEditorComponent,
  WorkingIndicatorOptions,
  WorkingStatusIndicator,
} from "../protocol/ui-types.js";

const WORKING_SPINNER_FRAMES = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"] as const;
const WORKING_SPINNER_INTERVAL_MS = 80;

export interface WorkingIndicatorHost {
  isRetired(): boolean;
  isRunning(): boolean;
  getEditorComponent(): CustomEditorComponent | undefined;
  run<T>(callback: () => T): T;
  changed(): void;
  markDirty(): void;
  report(error: unknown): void;
}

/**
 * Owns working-status configuration, animation timers, and both standalone row
 * and embedded editor-border working indicator rendering.
 */
export class WorkingIndicatorController {
  readonly #host: WorkingIndicatorHost;
  #configured = false;
  #visible = true;
  #message = "Working...";
  #indicator?: WorkingIndicatorOptions;
  #rowFrameIndex = 0;
  #rowTimer?: ReturnType<typeof setInterval>;

  #editorTimer?: ReturnType<typeof setInterval>;
  #editorFrameIndex = 0;
  #editorActive = false;
  #editorTarget?: CustomEditorComponent;

  constructor(host: WorkingIndicatorHost) {
    this.#host = host;
  }

  get configured(): boolean {
    return this.#configured;
  }

  #frames(): readonly string[] {
    return this.#indicator?.frames ?? WORKING_SPINNER_FRAMES;
  }

  #intervalMs(): number {
    const raw = this.#indicator?.intervalMs ?? WORKING_SPINNER_INTERVAL_MS;
    return Number.isFinite(raw) && raw > 0 ? Math.max(16, Math.round(raw)) : WORKING_SPINNER_INTERVAL_MS;
  }

  #stopRowTimer(): void {
    if (this.#rowTimer) {
      clearInterval(this.#rowTimer);
      this.#rowTimer = undefined;
    }
  }

  #stopEditorTimer(): void {
    if (this.#editorTimer) {
      clearInterval(this.#editorTimer);
      this.#editorTimer = undefined;
    }
  }

  #syncRowTimer(isRunning: boolean): void {
    const editor = this.#host.getEditorComponent();
    const needsRowTimer =
      isRunning
      && this.#configured
      && this.#visible
      && this.#indicator !== undefined
      && this.#frames().length > 1
      && !editor?.embedWorkingStatus;
    if (needsRowTimer && !this.#rowTimer) {
      const interval = this.#intervalMs();
      this.#rowTimer = setInterval(() => {
        const frames = this.#frames();
        if (this.#host.isRetired() || !this.#host.isRunning() || frames.length <= 1) {
          this.#stopRowTimer();
          return;
        }
        this.#rowFrameIndex = (this.#rowFrameIndex + 1) % frames.length;
        this.#host.changed();
      }, interval);
      this.#rowTimer.unref?.();
    } else if (!needsRowTimer && this.#rowTimer) {
      this.#stopRowTimer();
    }
  }

  sync(isRunning: boolean): void {
    this.#syncRowTimer(isRunning);
    const editor = this.#host.getEditorComponent();
    if (!editor || editor.embedWorkingStatus !== true || typeof editor.setWorkingStatusIndicator !== "function") {
      return;
    }
    if (this.#editorTarget !== editor) {
      this.#stopEditorTimer();
      this.#editorActive = false;
      this.#editorFrameIndex = 0;
      this.#editorTarget = editor;
    }
    const shouldShow = isRunning && this.#visible;
    if (shouldShow && !this.#editorActive) {
      this.#editorActive = true;
      this.#editorFrameIndex = 0;
      const indicator: WorkingStatusIndicator = {
        kind: "working",
        renderInBorder: (width: number) => {
          const frames = this.#frames();
          if (frames.length === 0) return truncateToWidth(this.#message, Math.max(1, width), "");
          const frame = frames[this.#editorFrameIndex % frames.length] ?? "";
          return truncateToWidth(`${frame} ${this.#message}`, Math.max(1, width), "");
        },
        renderSpinnerInBorder: () => {
          const frames = this.#frames();
          if (frames.length === 0) return "";
          return frames[this.#editorFrameIndex % frames.length] ?? "";
        },
      };
      try {
        this.#host.run(() => editor.setWorkingStatusIndicator?.(indicator));
      } catch (error) {
        this.#host.report(error);
      }
      if (this.#frames().length > 1) {
        this.#editorTimer = setInterval(() => {
          const frames = this.#frames();
          if (
            this.#host.isRetired()
            || this.#host.getEditorComponent() !== editor
            || !this.#editorActive
            || frames.length <= 1
          ) {
            this.#stopEditorTimer();
            return;
          }
          this.#editorFrameIndex = (this.#editorFrameIndex + 1) % frames.length;
          this.#host.changed();
        }, this.#intervalMs());
        this.#editorTimer.unref?.();
      }
      this.#host.markDirty();
    } else if (!shouldShow && this.#editorActive) {
      this.#editorActive = false;
      this.#stopEditorTimer();
      try {
        this.#host.run(() => editor.setWorkingStatusIndicator?.(undefined));
      } catch (error) {
        this.#host.report(error);
      }
      this.#host.markDirty();
    }
  }

  clearEditorIndicator(editor?: CustomEditorComponent): void {
    this.#stopEditorTimer();
    const target = editor ?? this.#editorTarget;
    const wasActive = this.#editorActive;
    this.#editorActive = false;
    this.#editorTarget = undefined;
    if (wasActive && target) {
      try {
        this.#host.run(() => target.setWorkingStatusIndicator?.(undefined));
      } catch (error) {
        this.#host.report(error);
      }
    }
  }

  setWorkingMessage(message = "Working..."): void {
    this.#configured = true;
    this.#message = message;
    this.sync(this.#host.isRunning());
    this.#host.changed();
  }

  setWorkingVisible(visible: boolean): void {
    this.#configured = true;
    this.#visible = visible;
    this.sync(this.#host.isRunning());
    this.#host.changed();
  }

  setWorkingIndicator(options?: WorkingIndicatorOptions): void {
    this.#indicator =
      options === undefined
        ? undefined
        : {
            ...(options.frames !== undefined ? { frames: [...options.frames] } : {}),
            ...(options.intervalMs !== undefined ? { intervalMs: options.intervalMs } : {}),
          };
    this.#configured = true;
    this.#rowFrameIndex = 0;
    this.#stopRowTimer();
    if (this.#editorTimer) {
      this.#stopEditorTimer();
      this.#editorActive = false;
    }
    this.sync(this.#host.isRunning());
    this.#host.changed();
  }

  buildWorkingRegion(snapshot: UiSnapshot): UiRegion | undefined {
    const editor = this.#host.getEditorComponent();
    if (!this.#configured || !this.#visible || !snapshot.isRunning || editor?.embedWorkingStatus) {
      return undefined;
    }
    if (this.#indicator !== undefined) {
      const frames = this.#frames();
      if (frames.length === 0) {
        return {
          id: "_working",
          placement: "aboveEditor",
          root: { id: "working", type: "text", text: this.#message, tone: "muted" },
        };
      }
      const frame = frames[this.#rowFrameIndex % frames.length] ?? "";
      return {
        id: "_working",
        placement: "aboveEditor",
        root: {
          id: "working",
          type: "custom",
          lines: [`${frame} ${this.#message}`],
          interactive: false,
          mouse: false,
          instanceId: "working-indicator",
          keyRelease: false,
        },
      };
    }
    return {
      id: "_working",
      placement: "aboveEditor",
      root: { id: "working", type: "progress", text: this.#message },
    };
  }

  retire(): void {
    this.#stopRowTimer();
    this.#stopEditorTimer();
    this.#editorActive = false;
    this.#editorTarget = undefined;
  }
}
