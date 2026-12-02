declare module "react-reconciler" {
  const createReconciler: (config: unknown) => unknown;
  export default createReconciler;
}

declare module "react-reconciler/constants.js" {
  const constants: {
    ConcurrentRoot: number;
    DefaultEventPriority: number;
    NoEventPriority: number;
  };
  export default constants;
}
