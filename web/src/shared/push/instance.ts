import * as pushApi from "../api/push";
import { PushController } from "./controller";
import { createBrowserPlatform } from "./platform";

export const pushController = new PushController(createBrowserPlatform(), pushApi);
