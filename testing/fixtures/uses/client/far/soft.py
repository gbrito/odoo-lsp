def parcels(env):
    if "x.parcel" in env:
        return env["x.parcel"].search([("carrier", "=", 1)])  # carrier:use


def table(env):
    env.cr.execute("DELETE FROM x_parcel")
