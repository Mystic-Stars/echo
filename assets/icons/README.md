# 图标（Lucide）

本目录的界面图标取自 [Lucide](https://lucide.dev)（https://github.com/lucide-icons/lucide%EF%BC%89%EF%BC%8C%E6%96%87%E4%BB%B6%E5%90%8D%E5%8D%B3 Lucide 图标名。

- 许可：**ISC License**，Copyright (c) for portions of Lucide are held by Cole Bemis 2013-2022 as part of Feather (MIT). All other copyright (c) for Lucide are held by Lucide Contributors 2022.
  ISC 允许在保留版权声明的前提下自由使用、修改和分发；关于页 / 安装包的第三方许可清单里需要列出 Lucide。
- 规格：`viewBox="0 0 24 24"`、`fill="none"`、`stroke="currentColor"`、`stroke-width="1.75"`（Lucide 默认是 2，按 DESIGN.md 第 4 节统一改成 1.75）、round caps / joins。
- 路径数据为手工按 Lucide 官方图标录入，后续如发现与官方有出入，以官方为准替换即可（保持 1.75 线宽）。
- `bar-chart-3` 在新版 Lucide 中已改名为 `chart-column`，这里沿用旧名。
- `move` 和 `route` 都提供了，用来表示鼠标里程，二选一即可。

## 在 Slint 里着色

Slint 渲染 SVG 时 `currentColor` 不一定会跟随文字颜色（一般会按黑色渲染）。图标都是单色，
**统一用 `colorize` 着色**，不要依赖 `currentColor`：

```slint
Image {
    source: @image-url("../../assets/icons/house.svg");
    width: 20px; height: 20px;
    colorize: selected ? Theme.accent-strong : Theme.text-2;
}
```
