using System;
using Autodesk.Revit.ApplicationServices;
using Autodesk.Revit.DB;
using Autodesk.Revit.UI;
using Autodesk.Revit.UI.Events;
using RvtHarness.Runtime;

namespace RvtHarness.Host
{
    public sealed class RvtRevitScope : RvtScope
    {
        private readonly UIApplication _uiApp;

        public RvtRevitScope(UIApplication uiApp)
        {
            _uiApp = uiApp;
        }

        public void SubscribeIdling(EventHandler<IdlingEventArgs> handler)
        {
            Subscribe(
                () => _uiApp.Idling += handler,
                () => _uiApp.Idling -= handler,
                label: "UIApplication.Idling");
        }

        public void Register(IUpdater updater, Document? doc = null, bool isOptional = true)
        {
            if (updater == null) throw new ArgumentNullException(nameof(updater));
            if (doc != null)
                UpdaterRegistry.RegisterUpdater(updater, doc, isOptional);
            else
                UpdaterRegistry.RegisterUpdater(updater, isOptional);

            var updaterId = updater.GetUpdaterId();
            OnDispose(() =>
            {
                if (UpdaterRegistry.IsUpdaterRegistered(updaterId))
                    UpdaterRegistry.UnregisterUpdater(updaterId);
            }, label: $"IUpdater:{updater.GetUpdaterName()}");
        }
    }

    public sealed class RvtContext : RvtContextBase
    {
        public UIApplication UIApplication { get; }
        public Application Application { get; }
        public Document? Document { get; }
        public new RvtRevitScope Scope { get; }

        public RvtContext(UIApplication uiApp, Document? doc)
        {
            UIApplication = uiApp ?? throw new ArgumentNullException(nameof(uiApp));
            Application = uiApp.Application;
            Document = doc;
            UIApplicationObject = uiApp;
            ApplicationObject = uiApp.Application;
            DocumentObject = doc;
            Scope = new RvtRevitScope(uiApp);
            base.Scope = Scope;
        }
    }
}
