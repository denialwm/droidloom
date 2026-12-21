/*
 * Copyright 2026 Denial OS / Droidloom Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 */

#pragma once

#include <atomic>
#include <functional>
#include <map>
#include <memory>
#include <string>
#include <vector>

#include <C2Component.h>
#include <util/C2InterfaceHelper.h>

#include "Component.h"

namespace droidloom::c2 {

// The Codec2 component store a Droidloom hardware codec service registers.
// A backend adds the components its hardware offers; a store without any
// leaves apps on Android's software codecs.
class Store : public C2ComponentStore {
public:
    Store();
    ~Store() override = default;

    const std::shared_ptr<C2ReflectorHelper>& reflector() const { return mReflector; }
    bool empty() const { return mEntries.empty(); }

    // Adds one component. Its interface is `Intf(reflector, arg)`;
    // `make(intf, id)` builds the component around a fresh interface.
    template <typename Intf, typename Arg, typename Make>
    void addComponent(C2Component::kind_t kind,
                      const std::string& name,
                      const std::string& mediaType,
                      Arg arg,
                      Make make) {
        auto reflector = mReflector;
        Entry entry;
        entry.traits = makeTraits(kind, name, mediaType);
        entry.makeComponent = [reflector, arg, make](c2_node_id_t id)
                -> std::shared_ptr<C2Component> {
            return make(std::make_shared<Intf>(reflector, arg), id);
        };
        entry.makeInterface = [reflector, arg, name](c2_node_id_t id)
                -> std::shared_ptr<C2ComponentInterface> {
            return std::make_shared<ComponentInterface<Intf>>(
                    name, id, std::make_shared<Intf>(reflector, arg));
        };
        insert(std::move(entry));
    }

    C2String getName() const override { return "default"; }
    c2_status_t createComponent(C2String name,
                                std::shared_ptr<C2Component>* const component) override;
    c2_status_t createInterface(C2String name,
                                std::shared_ptr<C2ComponentInterface>* const interface) override;
    std::vector<std::shared_ptr<const C2Component::Traits>> listComponents() override;
    c2_status_t copyBuffer(std::shared_ptr<C2GraphicBuffer> src,
                           std::shared_ptr<C2GraphicBuffer> dst) override;
    c2_status_t query_sm(const std::vector<C2Param*>& stackParams,
                         const std::vector<C2Param::Index>& heapParamIndices,
                         std::vector<std::unique_ptr<C2Param>>* const heapParams) const override;
    c2_status_t config_sm(const std::vector<C2Param*>& params,
                          std::vector<std::unique_ptr<C2SettingResult>>* const failures) override;
    std::shared_ptr<C2ParamReflector> getParamReflector() const override { return mReflector; }
    c2_status_t querySupportedParams_nb(
            std::vector<std::shared_ptr<C2ParamDescriptor>>* const params) const override;
    c2_status_t querySupportedValues_sm(
            std::vector<C2FieldSupportedValuesQuery>& fields) const override;

private:
    struct Entry {
        std::shared_ptr<const C2Component::Traits> traits;
        std::function<std::shared_ptr<C2Component>(c2_node_id_t)> makeComponent;
        std::function<std::shared_ptr<C2ComponentInterface>(c2_node_id_t)> makeInterface;
    };

    class StoreInterface : public C2InterfaceHelper {
    public:
        explicit StoreInterface(const std::shared_ptr<C2ReflectorHelper>& helper);

    private:
        static C2R SetIonUsage(bool mayBlock, C2P<C2StoreIonUsageInfo>& me);
        static C2R SetDmaBufUsage(bool mayBlock, C2P<C2StoreDmaBufUsageInfo>& me);

        std::shared_ptr<C2StoreIonUsageInfo> mIonUsageInfo;
        std::shared_ptr<C2StoreDmaBufUsageInfo> mDmaBufUsageInfo;
    };

    static std::shared_ptr<const C2Component::Traits> makeTraits(C2Component::kind_t kind,
                                                                 const std::string& name,
                                                                 const std::string& mediaType);
    void insert(Entry entry);

    std::shared_ptr<C2ReflectorHelper> mReflector;
    StoreInterface mInterface;
    std::map<C2String, Entry> mEntries;
    std::atomic<c2_node_id_t> mNextNodeId{1};
};

// Registers `store` as the Codec2 AIDL IComponentStore/default and serves
// Binder until the process ends. Returns only on failure.
int runStoreService(const std::shared_ptr<C2ComponentStore>& store);

}  // namespace droidloom::c2
