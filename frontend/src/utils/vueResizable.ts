import VueResizableCjs from 'vue-resizable'

// vue-resizable ships a CJS/UMD build with `__esModule: true`.
// Vite 8's consistent CJS interop returns `module.exports` for that case,
// so the Vue component lives on `.default`.
const VueResizable =
  (VueResizableCjs as unknown as { default?: typeof VueResizableCjs })
    .default ?? VueResizableCjs

export default VueResizable
