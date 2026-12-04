import React from "react";
import ReactDOM from "react-dom/client";
import { BrowserRouter } from "react-router-dom";
import App from "./App";
import { ThemeProvider } from "./components/theme";
import { initAuth } from "./auth/oidc";
import "./index.css";

initAuth().then(
  () => {
    ReactDOM.createRoot(document.getElementById("root")!).render(
      <React.StrictMode>
        <ThemeProvider>
          <BrowserRouter>
            <App />
          </BrowserRouter>
        </ThemeProvider>
      </React.StrictMode>,
    );
  },
  () => {
    document.getElementById("root")!.innerHTML =
      "<p>No fue posible iniciar sesion. Recarga para reintentar.</p>";
  },
);
