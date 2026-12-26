# rw/ui · room-watch 前端（Vite + 原生 TypeScript）

P3a 脚手架：极简启动页 + 自检 IPC（`invoke('ui_ready')`）。不引 React / 组件库等重型依赖（当前依赖仅 `@tauri-apps/api`；`@tauri-apps/cli` 为可选 devDependency，P3a 未用其打包）。

## 命令

```bash
cd ui
npm install            # 安装产物 node_modules/ 不入库
npm run dev            # 开发服务 http://127.0.0.1:5173（配 rw-app --no-default-features）
npm run build          # tsc --noEmit && vite build → dist/（Tauri frontendDist 指向这里）
npm run preview        # 本地预览 dist（非 Tauri 环境 invoke 会失败并显示「后端不可达」，属预期）
```

脚本：`dev` / `build` / `preview`（`package.json`）。Node 实测 v22.22.2、npm 10.9.7。

## 结构

```
index.html          启动页骨架（<title>room-watch</title>）
src/main.ts         DOMContentLoaded → invoke('ui_ready', {payload})，成功/失败更新状态文案
src/style.css       基础 token：深/浅两套 CSS 变量 + 字体栈（摘自 work/mockups/ui-draft.html），启动页布局
src/vite-env.d.ts   声明 *.css 副作用导入（TS 7 需要）
vite.config.ts      host 127.0.0.1、port 5173、strictPort、outDir dist
tsconfig.json       strict、ES2022、moduleResolution bundler
```

## 约定

- 字体栈、颜色/圆角/阴影变量统一走 `src/style.css` 的 `:root[data-theme="dark|light"]`，P3b 五页应直接复用，不另起一套。
- 后端调用统一走 `@tauri-apps/api/core` 的 `invoke`；浏览器直开（`vite preview`）时调用失败需优雅降级（当前 catch 后显示错误，不抛白屏）。
- P3a 不实现五页；构建产物 `dist/` 约 4 KB（index.html 0.84 kB、CSS 1.95 kB、JS 1.22 kB）。
