import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { stripTypeScriptTypes } from 'node:module';
import vm from 'node:vm';

const source = readFileSync(new URL('../apps/mobile/services/preview-image-menu.uts', import.meta.url), 'utf8');

/** 在捕获阶段执行真实监听器，分别模拟按下、松开时显示菜单的浏览器。 */
function fixture() {
  const listeners = new Map(), frames = [];
  class HTMLElement {
    style = { pointerEvents: 'auto' };
    matches(selector) { return selector === '.uni-preview-image-patch'; }
  }
  const mask = new HTMLElement();
  const document = { addEventListener(type, handler, capture) {
    assert.equal(capture, true);
    listeners.set(type, handler);
  } };
  const window = new EventTarget();
  vm.runInNewContext(stripTypeScriptTypes(source.replace('export ', '')) + '\nbindPreviewImageMenu()', {
    window, document, HTMLElement, requestAnimationFrame: callback => frames.push(callback)
  });
  function dispatch(type, button, target = mask, ctrlKey = false) {
    const event = new Event(type, { cancelable: true });
    window.dispatchEvent(event);
    let stopped = false;
    listeners.get(type)?.({ type, button, target, ctrlKey, stopPropagation() { stopped = true; } });
    assert.equal(event.defaultPrevented, false);
    return stopped;
  }
  return { mask, dispatch, render() { frames.splice(0).forEach(callback => callback()); } };
}

test('右键保留原图菜单，菜单先出现、松开先发生或窗口失焦后都恢复预览手势', () => {
  for (const end of ['contextmenu', 'mouseup', 'blur']) {
    const { mask, dispatch, render } = fixture();
    assert.equal(dispatch('mousedown', 2), true);
    assert.equal(mask.style.pointerEvents, 'none');
    dispatch(end, 2, {});
    assert.equal(mask.style.pointerEvents, 'none');
    render();
    assert.equal(mask.style.pointerEvents, 'auto');
    assert.equal(dispatch('mouseup', 2), true);
    assert.equal(dispatch('mousedown', 0), false);
  }
});

test('仅预览层过滤非主键和 Control 单击，左键、触摸与页面其他区域保持原行为', () => {
  const { mask, dispatch } = fixture();
  for (const type of ['mousedown', 'mouseup']) {
    assert.equal(dispatch(type, 0), false);
    assert.equal(dispatch(type, 1), true);
    assert.equal(dispatch(type, 2, {}), false);
  }
  assert.equal(dispatch('touchstart'), false);
  assert.equal(mask.style.pointerEvents, 'auto');
  assert.equal(dispatch('mousedown', 0, mask, true), true);
  assert.equal(mask.style.pointerEvents, 'none');
});
