from odoo.http import Controller, request


class Schema(BaseModel):
    gross_kg: float = 0  # possible


class Api(Controller):
    def parcels(self):
        parcels = request.env["x.parcel"].search([("gross_kg", ">", 1)])  # use
        return [parcel.gross_kg for parcel in parcels]  # use
