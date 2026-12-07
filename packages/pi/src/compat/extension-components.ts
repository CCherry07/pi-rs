import {
  Container,
  Editor,
  Input,
  Spacer,
  Text,
  getKeybindings,
  type EditorOptions,
  type Focusable,
  type KeybindingsManager,
  type TUI,
} from "@earendil-works/pi-tui";

import { keyHint, rawKeyHint } from "../ui/custom-editor.js";
import { getEditorTheme, piTheme } from "../ui/component-adapter.js";
import { DynamicBorder } from "./ui-and-system.js";

class CountdownTimer {
  #timer: ReturnType<typeof setInterval> | undefined;
  #remainingSeconds: number;

  constructor(
    timeoutMs: number,
    tui: TUI,
    onTick: (remainingSeconds: number) => void,
    onExpire: () => void,
  ) {
    this.#remainingSeconds = Math.max(1, Math.ceil(timeoutMs / 1000));
    onTick(this.#remainingSeconds);
    this.#timer = setInterval(() => {
      this.#remainingSeconds -= 1;
      if (this.#remainingSeconds <= 0) {
        this.dispose();
        onExpire();
        return;
      }
      onTick(this.#remainingSeconds);
      tui.requestRender();
    }, 1000);
    this.#timer.unref?.();
  }

  dispose(): void {
    if (this.#timer) {
      clearInterval(this.#timer);
      this.#timer = undefined;
    }
  }
}

export interface ExtensionSelectorOptions {
  tui?: TUI;
  timeout?: number;
  onToggleToolsExpanded?: () => void;
  description?: string;
}

/** Generic keyboard-navigable selector component matching legacy Pi. */
export class ExtensionSelectorComponent extends Container {
  #options: string[];
  #selectedIndex = 0;
  #listContainer: Container;
  #onSelectCallback: (option: string) => void;
  #onCancelCallback: () => void;
  #titleText: Text;
  #baseTitle: string;
  #countdown: CountdownTimer | undefined;
  #onToggleToolsExpanded: (() => void) | undefined;

  constructor(
    title: string,
    options: string[],
    onSelect: (option: string) => void,
    onCancel: () => void,
    opts?: ExtensionSelectorOptions,
  ) {
    super();
    this.#options = options;
    this.#onSelectCallback = onSelect;
    this.#onCancelCallback = onCancel;
    this.#onToggleToolsExpanded = opts?.onToggleToolsExpanded;
    this.#baseTitle = title;

    this.addChild(new DynamicBorder());
    this.addChild(new Spacer(1));

    this.#titleText = new Text(piTheme.fg("accent", piTheme.bold(title)), 1, 0);
    this.addChild(this.#titleText);
    if (opts?.description) {
      this.addChild(new Spacer(1));
      this.addChild(new Text(piTheme.fg("text", opts.description), 1, 0));
    }
    this.addChild(new Spacer(1));

    if (opts?.timeout && opts.timeout > 0 && opts.tui) {
      this.#countdown = new CountdownTimer(
        opts.timeout,
        opts.tui,
        s => this.#titleText.setText(piTheme.fg("accent", piTheme.bold(`${this.#baseTitle} (${s}s)`))),
        () => this.#onCancelCallback(),
      );
    }

    this.#listContainer = new Container();
    this.addChild(this.#listContainer);
    this.addChild(new Spacer(1));
    this.addChild(
      new Text(
        `${rawKeyHint("↑↓", "navigate")}  ${keyHint("tui.select.confirm", "select")}  ${keyHint("tui.select.cancel", "cancel")}`,
        1,
        0,
      ),
    );
    this.addChild(new Spacer(1));
    this.addChild(new DynamicBorder());

    this.#updateList();
  }

  #updateList(): void {
    this.#listContainer.clear();
    const maxVisible = 10;
    const startIndex = Math.max(
      0,
      Math.min(this.#selectedIndex - Math.floor(maxVisible / 2), this.#options.length - maxVisible),
    );
    const endIndex = Math.min(startIndex + maxVisible, this.#options.length);

    for (let i = startIndex; i < endIndex; i += 1) {
      const option = this.#options[i] ?? "";
      const isSelected = i === this.#selectedIndex;
      const text = isSelected
        ? piTheme.fg("accent", "→ ") + piTheme.fg("accent", option)
        : `  ${piTheme.fg("text", option)}`;
      this.#listContainer.addChild(new Text(text, 1, 0));
    }

    if (startIndex > 0 || endIndex < this.#options.length) {
      const scrollInfo = piTheme.fg("muted", `  (${this.#selectedIndex + 1}/${this.#options.length})`);
      this.#listContainer.addChild(new Text(scrollInfo, 0, 0));
    }
  }

  handleInput(keyData: string): void {
    const kb = getKeybindings();
    if (kb.matches(keyData, "app.tools.expand" as never)) {
      this.#onToggleToolsExpanded?.();
    } else if (kb.matches(keyData, "tui.select.up") || keyData === "k") {
      this.#selectedIndex = Math.max(0, this.#selectedIndex - 1);
      this.#updateList();
    } else if (kb.matches(keyData, "tui.select.down") || keyData === "j") {
      this.#selectedIndex = Math.min(Math.max(0, this.#options.length - 1), this.#selectedIndex + 1);
      this.#updateList();
    } else if (kb.matches(keyData, "tui.select.confirm") || keyData === "\n") {
      const selected = this.#options[this.#selectedIndex];
      if (selected !== undefined) this.#onSelectCallback(selected);
    } else if (kb.matches(keyData, "tui.select.cancel")) {
      this.#onCancelCallback();
    }
  }

  dispose(): void {
    this.#countdown?.dispose();
  }
}

export interface ExtensionInputOptions {
  tui?: TUI;
  timeout?: number;
  initialValue?: string;
  description?: string;
}

/** Single-line bordered text input component matching legacy Pi. */
export class ExtensionInputComponent extends Container implements Focusable {
  #input: Input;
  #onSubmitCallback: (value: string) => void;
  #onCancelCallback: () => void;
  #titleText: Text;
  #baseTitle: string;
  #countdown: CountdownTimer | undefined;
  #focused = false;

  get focused(): boolean {
    return this.#focused;
  }

  set focused(value: boolean) {
    this.#focused = value;
    this.#input.focused = value;
  }

  constructor(
    title: string,
    _placeholder: string | undefined,
    onSubmit: (value: string) => void,
    onCancel: () => void,
    opts?: ExtensionInputOptions,
  ) {
    super();
    this.#onSubmitCallback = onSubmit;
    this.#onCancelCallback = onCancel;
    this.#baseTitle = title;

    this.addChild(new DynamicBorder());
    this.addChild(new Spacer(1));

    this.#titleText = new Text(piTheme.fg("accent", title), 1, 0);
    this.addChild(this.#titleText);
    if (opts?.description) {
      this.addChild(new Spacer(1));
      this.addChild(new Text(piTheme.fg("text", opts.description), 1, 0));
    }
    this.addChild(new Spacer(1));

    if (opts?.timeout && opts.timeout > 0 && opts.tui) {
      this.#countdown = new CountdownTimer(
        opts.timeout,
        opts.tui,
        s => this.#titleText.setText(piTheme.fg("accent", `${this.#baseTitle} (${s}s)`)),
        () => this.#onCancelCallback(),
      );
    }

    this.#input = new Input();
    if (opts?.initialValue) this.#input.setValue(opts.initialValue);
    this.addChild(this.#input);
    this.addChild(new Spacer(1));
    this.addChild(
      new Text(`${keyHint("tui.select.confirm", "submit")}  ${keyHint("tui.select.cancel", "cancel")}`, 1, 0),
    );
    this.addChild(new Spacer(1));
    this.addChild(new DynamicBorder());
  }

  handleInput(keyData: string): void {
    const kb = getKeybindings();
    if (kb.matches(keyData, "tui.select.confirm") || keyData === "\n") {
      this.#onSubmitCallback(this.#input.getValue());
    } else if (kb.matches(keyData, "tui.select.cancel")) {
      this.#onCancelCallback();
    } else {
      this.#input.handleInput(keyData);
    }
  }

  dispose(): void {
    this.#countdown?.dispose();
  }
}

export interface ExtensionEditorOptions extends EditorOptions {
  description?: string;
}

/** Multi-line bordered editor component matching legacy Pi. */
export class ExtensionEditorComponent extends Container implements Focusable {
  #editor: Editor;
  #onSubmitCallback: (value: string) => void;
  #onCancelCallback: () => void;
  #focused = false;

  get focused(): boolean {
    return this.#focused;
  }

  set focused(value: boolean) {
    this.#focused = value;
    this.#editor.focused = value;
  }

  constructor(
    tui: TUI,
    _keybindings: KeybindingsManager,
    title: string,
    prefill: string | undefined,
    onSubmit: (value: string) => void,
    onCancel: () => void,
    options?: ExtensionEditorOptions,
  ) {
    super();
    this.#onSubmitCallback = onSubmit;
    this.#onCancelCallback = onCancel;
    const { description, ...editorOptions } = options ?? {};

    this.addChild(new DynamicBorder());
    this.addChild(new Spacer(1));
    this.addChild(new Text(piTheme.fg("accent", title), 1, 0));
    if (description) {
      this.addChild(new Spacer(1));
      this.addChild(new Text(piTheme.fg("text", description), 1, 0));
    }
    this.addChild(new Spacer(1));

    this.#editor = new Editor(tui, getEditorTheme(), editorOptions);
    if (prefill) this.#editor.setText(prefill);
    this.#editor.onSubmit = (text: string) => {
      this.#onSubmitCallback(text);
    };
    this.addChild(this.#editor);
    this.addChild(new Spacer(1));
    const hint =
      `${keyHint("tui.input.submit", "submit")}  ${keyHint("tui.input.newLine", "newline")}  ${keyHint("tui.select.cancel", "cancel")}`;
    this.addChild(new Text(hint, 1, 0));
    this.addChild(new Spacer(1));
    this.addChild(new DynamicBorder());
  }

  handleInput(keyData: string): void {
    const kb = getKeybindings();
    if (kb.matches(keyData, "tui.select.cancel")) {
      this.#onCancelCallback();
      return;
    }
    this.#editor.handleInput(keyData);
  }
}
