import { mount } from "svelte";
import "@elocutio/desktop-ui/app.css";
import App from "@elocutio/desktop-ui/App.svelte";

const app = mount(App, {
  target: document.getElementById("app")!,
});

export default app;
