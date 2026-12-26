import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "./App.css";
import UsagePopover from "./UsagePopover";

createRoot(document.getElementById("popover-root")!).render(
  <StrictMode>
    <UsagePopover />
  </StrictMode>,
);
