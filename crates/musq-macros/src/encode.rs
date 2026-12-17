use proc_macro2::TokenStream;
use quote::quote;
use syn::{DeriveInput, Type, parse_quote};

use super::core;

/// Expand an `Encode` derive into the corresponding implementation.
pub fn expand_derive_encode(input: &DeriveInput) -> syn::Result<TokenStream> {
    expand(input, false)
}

/// Expand the encode half of a `Codec` derive.
pub fn expand_codec_encode(input: &DeriveInput) -> syn::Result<TokenStream> {
    expand(input, true)
}

/// Expand an encode implementation with the selected checked-decode policy.
fn expand(input: &DeriveInput, allow_try_from: bool) -> syn::Result<TokenStream> {
    core::expand_type_derive(
        input,
        allow_try_from,
        &expand_struct,
        &expand_repr_enum,
        &expand_enum,
    )
}

/// Expand a string-backed enum encode implementation.
fn expand_enum(
    container: &core::TypeContainer,
    variants: &[core::TypeVariant],
) -> syn::Result<TokenStream> {
    let ident = &container.ident;
    let generics = &container.generics;
    let musq = core::musq_path();
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    let value_arms = variants.iter().map(|v| {
        let id = &v.ident;
        let name = container.rename_all.resolve(v.rename.as_deref(), &v.ident);
        quote!(#ident :: #id => #name,)
    });

    Ok(quote!(
        #[automatically_derived]
        impl #impl_generics #musq::encode::Encode for #ident #ty_generics #where_clause {
            fn encode(&self) -> ::std::result::Result<#musq::Value, #musq::error::EncodeError> {
                let val = match self {
                    #(#value_arms)*
                };
                <&::std::primitive::str as #musq::encode::Encode>::encode(&val)
            }
        }
    ))
}

/// Expand a repr enum encode implementation.
fn expand_repr_enum(
    container: &core::TypeContainer,
    variants: &[core::TypeVariant],
    repr: &Type,
) -> syn::Result<TokenStream> {
    let ident = &container.ident;
    let generics = &container.generics;
    let musq = core::musq_path();
    let mut generics = generics.clone();
    generics
        .make_where_clause()
        .predicates
        .push(parse_quote!(#repr: #musq::encode::Encode));
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();

    let mut values = Vec::new();
    for v in variants {
        let id = &v.ident;
        values.push(quote!(#ident :: #id => (#ident :: #id as #repr),));
    }

    Ok(quote!(
        #[automatically_derived]
        impl #impl_generics #musq::encode::Encode for #ident #ty_generics #where_clause {
            fn encode(&self) -> ::std::result::Result<#musq::Value, #musq::error::EncodeError> {
                let value = match self {
                    #(#values)*
                };

                <#repr as #musq::encode::Encode>::encode(&value)
            }
        }
    ))
}

/// Expand a tuple struct encode implementation.
fn expand_struct(
    container: &core::TypeContainer,
    field: &core::TypeField,
) -> syn::Result<TokenStream> {
    let ident = &container.ident;
    let ty = &field.ty;
    let musq = core::musq_path();

    // extract type generics
    let generics = &container.generics;
    let (_, ty_generics, _) = generics.split_for_impl();

    // add the Encode bound to the where clause
    let mut generics = generics.clone();

    generics
        .make_where_clause()
        .predicates
        .push(parse_quote!(#ty: #musq::encode::Encode));
    let (impl_generics, _, where_clause) = generics.split_for_impl();

    Ok(quote!(
        #[automatically_derived]
        impl #impl_generics #musq::encode::Encode for #ident #ty_generics
        #where_clause
        {
            fn encode(&self) -> ::std::result::Result<#musq::Value, #musq::error::EncodeError> {
                <#ty as #musq::encode::Encode>::encode(&self.0)
            }
        }
    ))
}
